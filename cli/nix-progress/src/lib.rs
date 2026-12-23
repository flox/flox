//! Download progress read from Nix's `--log-format internal-json` output.
//!
//! With that log format Nix writes one JSON object per line to stderr,
//! prefixed with `@nix `. Activities (a download, copying a path, ...) are
//! started and stopped, and report results in between. This crate keeps the
//! few numbers needed to tell the user how much has been downloaded, the same
//! way Nix's own progress bar does.
//!
//! Commands whose output is fed to [DownloadProgress] must be run with
//! [LOG_FORMAT_ARGS].
//!
//! # Where the format is defined
//!
//! - Activity and result types: the `ActivityType` and `ResultType` enums in
//!   Nix's `src/libutil/include/nix/util/logging.hh`.
//! - The JSON lines: `JSONLogger` in `src/libutil/logging.cc`. Each line has
//!   an `action` (`start`, `stop`, `result`, `msg`, ...) and the activity
//!   `id` it belongs to. `start` lines also carry the activity `type` and
//!   the id of its `parent` activity (`0` for none).
//! - What the numbers mean: Nix's own progress bar in
//!   `src/libmain/progress-bar.cc`, which reads the same results.
//!
//! # Result fields
//!
//! `result` lines carry a result `type` and a `fields` array of numbers and
//! strings whose meaning depends on that type. Only two result types are
//! used here:
//!
//! - `resProgress` (105), `fields = [done, expected, running, failed]`.
//!   The unit depends on the activity that reports it. For an
//!   `actFileTransfer` (101) it is bytes of that one download. For an
//!   `actCopyPaths` (103) it is a count of store paths.
//! - `resSetExpected` (106), `fields = [activity type, expected]`.
//!   An activity announces how much work of the given activity type it
//!   expects its children to do. For `actFileTransfer` that is the total
//!   download size in bytes.

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde::Deserialize;

/// Arguments that make `nix` log in the format [DownloadProgress] reads.
///
/// They must come before a `--` end of options marker.
pub const LOG_FORMAT_ARGS: [&str; 2] = ["--log-format", "internal-json"];

const LOG_PREFIX: &str = "@nix ";

/// The Nix activity types used here, from `ActivityType` in `logging.hh`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "u64")]
enum ActivityType {
    /// `actCopyPath`: copying one store path, e.g. from a substituter.
    CopyPath,
    /// `actFileTransfer`: a single download or upload.
    FileTransfer,
    /// `actCopyPaths`: copying a set of store paths.
    CopyPaths,
    /// Any other activity, which is only tracked by id.
    Other(u64),
}

impl From<u64> for ActivityType {
    fn from(value: u64) -> Self {
        match value {
            100 => ActivityType::CopyPath,
            101 => ActivityType::FileTransfer,
            103 => ActivityType::CopyPaths,
            other => ActivityType::Other(other),
        }
    }
}

/// The Nix result types used here, from `ResultType` in `logging.hh`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "u64")]
enum ResultType {
    /// `resProgress`: `fields = [done, expected, running, failed]`.
    Progress,
    /// `resSetExpected`: `fields = [activity type, expected]`.
    SetExpected,
    /// Any other result, which is ignored.
    Other(u64),
}

impl From<u64> for ResultType {
    fn from(value: u64) -> Self {
        match value {
            105 => ResultType::Progress,
            106 => ResultType::SetExpected,
            other => ResultType::Other(other),
        }
    }
}

/// One line of `internal-json` output, see the crate docs.
#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
enum LogLine {
    Start {
        id: u64,
        #[serde(rename = "type")]
        activity_type: ActivityType,
        /// Id of the activity that started this one, `0` for none.
        #[serde(default)]
        parent: u64,
    },
    Stop {
        id: u64,
    },
    Result {
        id: u64,
        #[serde(rename = "type")]
        result_type: ResultType,
        /// Numbers and strings whose meaning depends on `result_type`.
        #[serde(default)]
        fields: Vec<serde_json::Value>,
    },
    Msg {
        msg: String,
    },
    #[serde(other)]
    Other,
}

/// How much of the packages being substituted has been downloaded so far.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DownloadProgress {
    /// Bytes downloaded by transfers that have finished.
    finished_bytes: u64,
    /// Bytes downloaded by transfers that are still running, by activity id.
    running_bytes: HashMap<u64, u64>,
    /// Expected download size as last reported by each activity, by activity id.
    expected_bytes: HashMap<u64, u64>,
    /// Number of store paths copied so far and in total, from the latest
    /// `actCopyPaths` activity. These are counts, not store path ids.
    paths: Option<(u64, u64)>,
    /// Activity types by id, to tell package downloads from metadata queries.
    activity_types: HashMap<u64, ActivityType>,
    /// Downloads of package contents (NARs), as opposed to `.narinfo` lookups.
    nar_transfers: HashSet<u64>,
}

impl DownloadProgress {
    /// Update the progress from one line of Nix's stderr.
    ///
    /// Returns the human readable text of the line, if any,
    /// so that callers can still log or report Nix's messages.
    pub fn ingest(&mut self, line: &str) -> Option<String> {
        let Some(json) = line.strip_prefix(LOG_PREFIX) else {
            return Some(line.to_string());
        };
        let Ok(parsed) = serde_json::from_str::<LogLine>(json) else {
            return Some(line.to_string());
        };

        match parsed {
            LogLine::Start {
                id,
                activity_type,
                parent,
            } => {
                self.activity_types.insert(id, activity_type);
                // A file transfer started by copying a store path downloads
                // the package contents. Other transfers fetch metadata.
                let is_nar_download = activity_type == ActivityType::FileTransfer
                    && self.activity_types.get(&parent) == Some(&ActivityType::CopyPath);
                if is_nar_download {
                    self.nar_transfers.insert(id);
                    self.running_bytes.insert(id, 0);
                }
            },
            LogLine::Stop { id } => {
                self.activity_types.remove(&id);
                self.nar_transfers.remove(&id);
                if let Some(done) = self.running_bytes.remove(&id) {
                    self.finished_bytes += done;
                }
            },
            LogLine::Result {
                id,
                result_type,
                fields,
            } => {
                let numbers: Vec<u64> = fields.iter().filter_map(|f| f.as_u64()).collect();
                match (result_type, numbers.as_slice()) {
                    // `[done, expected, running, failed]`
                    (ResultType::Progress, [done, expected, ..]) => {
                        if self.nar_transfers.contains(&id) {
                            // Bytes of this one download.
                            self.running_bytes.insert(id, *done);
                        } else if self.activity_types.get(&id) == Some(&ActivityType::CopyPaths) {
                            // Counts of store paths.
                            self.paths = Some((*done, *expected));
                        }
                    },
                    // `[activity type, expected]`
                    (ResultType::SetExpected, [activity_type, expected])
                        if ActivityType::from(*activity_type) == ActivityType::FileTransfer =>
                    {
                        // Total bytes to download.
                        self.expected_bytes.insert(id, *expected);
                    },
                    _ => {},
                }
            },
            LogLine::Msg { msg } => return Some(msg),
            LogLine::Other => {},
        }
        None
    }

    /// A snapshot of the progress for display.
    pub fn summary(&self) -> DownloadSummary {
        let expected: u64 = self.expected_bytes.values().sum();
        DownloadSummary {
            bytes_done: self.finished_bytes + self.running_bytes.values().sum::<u64>(),
            bytes_expected: (expected > 0).then_some(expected),
            paths: self.paths,
        }
    }
}

/// Download progress ready to show to the user.
///
/// The expected size can grow while Nix discovers more paths to fetch,
/// so it is shown as reported rather than fixed up front.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadSummary {
    pub bytes_done: u64,
    pub bytes_expected: Option<u64>,
    /// Number of store paths `(done, expected)`. Counts, not store path ids.
    pub paths: Option<(u64, u64)>,
}

impl fmt::Display for DownloadSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let done = HumanBytes(self.bytes_done);
        match self.bytes_expected {
            Some(expected) => {
                let percent = (self.bytes_done.min(expected) * 100) / expected;
                write!(f, "{done} / {} ({percent}%)", HumanBytes(expected))?;
            },
            None => write!(f, "{done}")?,
        }
        if let Some((done, expected)) = self.paths.filter(|(_, expected)| *expected > 0) {
            write!(f, ", {done}/{expected} paths")?;
        }
        Ok(())
    }
}

/// Bytes in binary units, as Nix shows them.
struct HumanBytes(u64);

impl fmt::Display for HumanBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
        if self.0 < 1024 {
            return write!(f, "{} B", self.0);
        }
        let mut value = self.0 as f64 / 1024.0;
        let mut unit = UNITS[0];
        for next in &UNITS[1..] {
            if value < 1024.0 {
                break;
            }
            value /= 1024.0;
            unit = next;
        }
        write!(f, "{value:.1} {unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from a real `nix build --log-format internal-json` substitution.
    const NIX_LOG: &str = r#"@nix {"action":"start","id":1,"level":4,"parent":0,"text":"querying info","type":109}
@nix {"action":"start","fields":["https://cache.nixos.org/abc.narinfo"],"id":2,"level":4,"parent":1,"text":"downloading","type":101}
@nix {"action":"result","fields":[1555,1555,0,0],"id":2,"type":105}
@nix {"action":"stop","id":2}
@nix {"action":"stop","id":1}
@nix {"action":"start","id":10,"level":0,"parent":0,"text":"","type":102}
@nix {"action":"start","id":11,"level":0,"parent":0,"text":"","type":103}
@nix {"action":"result","fields":[101,3145728],"id":10,"type":106}
@nix {"action":"result","fields":[100,9437184],"id":10,"type":106}
@nix {"action":"msg","level":3,"msg":"these 2 paths will be fetched (3.00 MiB download, 9.00 MiB unpacked):"}
@nix {"action":"result","fields":[0,2,0,0],"id":11,"type":105}
@nix {"action":"start","id":20,"level":0,"parent":0,"text":"","type":108}
@nix {"action":"start","id":21,"level":3,"parent":20,"text":"copying path","type":100}
@nix {"action":"start","fields":["https://cache.nixos.org/nar/a.nar.zst"],"id":22,"level":4,"parent":21,"text":"downloading","type":101}
@nix {"action":"result","fields":[1048576,2097152,0,0],"id":22,"type":105}"#;

    fn ingest_all(progress: &mut DownloadProgress, log: &str) -> Vec<String> {
        log.lines()
            .filter_map(|line| progress.ingest(line))
            .collect()
    }

    #[test]
    fn counts_package_downloads_but_not_metadata() {
        let mut progress = DownloadProgress::default();
        let messages = ingest_all(&mut progress, NIX_LOG);

        assert_eq!(progress.summary(), DownloadSummary {
            bytes_done: 1048576,
            bytes_expected: Some(3145728),
            paths: Some((0, 2)),
        });
        assert_eq!(messages, vec![
            "these 2 paths will be fetched (3.00 MiB download, 9.00 MiB unpacked):".to_string()
        ]);
    }

    #[test]
    fn keeps_bytes_of_finished_downloads() {
        let mut progress = DownloadProgress::default();
        ingest_all(&mut progress, NIX_LOG);
        ingest_all(
            &mut progress,
            r#"@nix {"action":"result","fields":[2097152,2097152,0,0],"id":22,"type":105}
@nix {"action":"stop","id":22}
@nix {"action":"stop","id":21}
@nix {"action":"result","fields":[1,2,0,0],"id":11,"type":105}
@nix {"action":"start","id":23,"level":3,"parent":20,"text":"copying path","type":100}
@nix {"action":"start","id":24,"level":4,"parent":23,"text":"downloading","type":101}
@nix {"action":"result","fields":[524288,1048576,0,0],"id":24,"type":105}"#,
        );

        assert_eq!(progress.summary(), DownloadSummary {
            bytes_done: 2621440,
            bytes_expected: Some(3145728),
            paths: Some((1, 2)),
        });
    }

    /// A real substitution of `jq` and `hello` (5 paths, 1.6 MiB download)
    /// by Nix 2.36.1 into an empty store, so the downloads ran in that Nix.
    /// Since 2.36 Nix sends at most ten progress results per second for a
    /// download, plus one with the final size when it completes.
    /// Trimmed by dropping all but the last progress result of each
    /// `actCopyPath`, which this crate ignores.
    const NIX_2_36_LOG: &str = include_str!("../testdata/nix-2.36.1-substitute.txt");

    #[test]
    fn reads_nix_2_36_substitution() {
        let mut progress = DownloadProgress::default();
        let mut previous_bytes = 0;
        let mut messages = Vec::new();
        for line in NIX_2_36_LOG.lines() {
            messages.extend(progress.ingest(line));
            let summary = progress.summary();
            assert!(summary.bytes_done >= previous_bytes, "progress went back");
            if let Some(expected) = summary.bytes_expected {
                assert!(summary.bytes_done <= expected, "more than expected");
            }
            previous_bytes = summary.bytes_done;
        }

        let summary = progress.summary();
        assert_eq!(summary, DownloadSummary {
            bytes_done: 1711713,
            bytes_expected: Some(1711713),
            paths: Some((5, 5)),
        });
        assert_eq!(summary.to_string(), "1.6 MiB / 1.6 MiB (100%), 5/5 paths");
        assert_eq!(
            messages.first().map(String::as_str),
            Some("these 5 paths will be fetched (1.6 MiB download, 44.9 MiB unpacked):")
        );
    }

    #[test]
    fn passes_through_lines_that_are_not_json() {
        let mut progress = DownloadProgress::default();
        let messages = ingest_all(&mut progress, "error: some plain error\n@nix {not json");

        assert_eq!(messages, vec![
            "error: some plain error".to_string(),
            "@nix {not json".to_string()
        ]);
        assert_eq!(progress.summary(), DownloadSummary {
            bytes_done: 0,
            bytes_expected: None,
            paths: None,
        });
    }

    #[test]
    fn summary_display() {
        let cases = [
            (
                DownloadSummary {
                    bytes_done: 1048576,
                    bytes_expected: Some(3145728),
                    paths: Some((0, 2)),
                },
                "1.0 MiB / 3.0 MiB (33%), 0/2 paths",
            ),
            (
                DownloadSummary {
                    bytes_done: 1536,
                    bytes_expected: None,
                    paths: None,
                },
                "1.5 KiB",
            ),
            (
                // The expected size can lag behind while Nix discovers paths.
                DownloadSummary {
                    bytes_done: 5 * 1024 * 1024 * 1024,
                    bytes_expected: Some(4 * 1024 * 1024 * 1024),
                    paths: Some((3, 3)),
                },
                "5.0 GiB / 4.0 GiB (100%), 3/3 paths",
            ),
        ];
        for (summary, expected) in cases {
            assert_eq!(summary.to_string(), expected);
        }
    }
}
