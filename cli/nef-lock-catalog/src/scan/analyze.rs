//! Analyze a single NEF expression. `analyze_file_at` parses a file,
//! discovers the catalog references it makes, and follows `import` forwards
//! into the files they name. The syntax-tree walk that finds the references
//! (`Walker`) records facts only; `analyze_file_at` performs the import IO
//! and is the module's entry point.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use flox_core::canonical_path::CanonicalPath;
use rnix::ast;
use rnix::ast::HasEntry;
use rowan::ast::AstNode;
use tracing::{debug, warn};

use super::attr_path::{attr_static_name, ident_name, static_str_content};
use super::{AttrPath, ImportSite, ScanError};

/// Where a path was first found. Kept alongside the path so that one which
/// turns out to be unlockable — only decidable once forwarding has rewritten
/// it into the top-level namespace — is still reported against the file and
/// line it came from.
#[derive(Debug, Clone)]
pub(super) struct RefSource {
    pub(super) file: PathBuf,
    pub(super) position: (usize, usize),
}

/// Catalog references and dependency attr-paths extracted from one file.
#[derive(Debug)]
pub(super) struct FileInfo {
    /// Catalog attr-paths referenced by the file, rewritten into the
    /// namespace of whoever imported it, each with the source it was found at.
    ///
    /// Paths rather than [CatalogRef]s: whether one can be locked depends on
    /// its depth below the top-level root, which a file scanned through a
    /// forwarded namespace does not know. The graph converts them once the
    /// rewriting is done.
    pub(super) refs: BTreeMap<AttrPath, RefSource>,
    /// Attr-paths of the packages this file depends on, resolved by the
    /// package graph's closure expansion. The first component is the
    /// dependency argument; any further components are members selected on it
    /// (a sibling attribute set), e.g. `["python3Packages", "isdr-zk-client"]`
    /// for `python3Packages.isdr-zk-client`. A bare argument is a single
    /// component.
    pub(super) dependency_args: Vec<Vec<String>>,
}

/// Source context for verbose reference reporting: the file a reference was
/// found in plus its text, used to turn a byte offset into a
/// 1-based `line:column`.
#[derive(Clone, Debug)]
struct ScanCtx<'a> {
    path: &'a Path,
    content: &'a str,
}

impl ScanCtx<'_> {
    /// Where in this file `offset` falls, for reporting a path that turns out
    /// not to be lockable.
    fn source_at(&self, offset: usize) -> RefSource {
        RefSource {
            file: self.path.to_path_buf(),
            position: line_col(self.content, offset),
        }
    }

    /// Emit a `debug` event locating one discovered reference at `offset` (a
    /// byte offset into the file). Surfaced by `lock --verbose`.
    fn report(&self, offset: usize, reference: &str) {
        let (line, column) = line_col(self.content, offset);
        debug!(reference, file = %self.path.display(), line, column, "catalog reference");
    }

    /// Warn that an import with a dynamic path forwards a catalog namespace
    /// the scanner cannot follow.
    fn warn_dynamic_import(&self, offset: usize) {
        let (line, column) = line_col(self.content, offset);
        warn!(
            file = %self.path.display(),
            line,
            column,
            "import path is not statically known; the imported file is not scanned for catalog references",
        );
    }

    /// Warn that an import argument names a catalog root without forwarding
    /// it, so the imported file is not scanned through that name.
    fn warn_unfollowed_import(&self, offset: usize, name: &str) {
        let (line, column) = line_col(self.content, offset);
        warn!(
            name,
            file = %self.path.display(),
            line,
            column,
            "import argument is not the catalog namespace; the imported file is not scanned through it",
        );
    }
}

/// Parse a Nix file, rejecting any syntax error.
///
/// rnix is error-tolerant: `Parse::tree` yields a partial tree for a malformed
/// file, so an unchecked parse silently drops the references in the broken
/// region. The error is carried as the scan error's source, so its own
/// rendering describes what the parser rejected. It locates itself by byte
/// offset, so the position is resolved here, where the content is in hand.
///
/// A malformed file can produce several errors, and only the first is reported,
/// for simplicity.
/// The main objective is to report that the file failed to parse,
/// other tools are in a better place to report details.
fn parse_nix(content: &str, path: &Path) -> Result<rnix::Root, ScanError> {
    let parse = rnix::Root::parse(content);
    let Some(error) = parse.errors().first() else {
        return Ok(parse.tree());
    };
    Err(ScanError::UnparsableFile {
        file: path.to_path_buf(),
        position: parse_error_offset(error).map(|offset| line_col(content, offset)),
        error: error.clone(),
    })
}

/// The byte offset a parse error points at. `None` for the variants that carry
/// no source range (end-of-file and recursion-limit errors).
fn parse_error_offset(error: &rnix::ParseError) -> Option<usize> {
    use rnix::ParseError;

    let range = match error {
        ParseError::Unexpected(range)
        | ParseError::UnexpectedExtra(range)
        | ParseError::UnexpectedDoubleBind(range)
        | ParseError::UnexpectedWanted(_, range, _)
        | ParseError::DuplicatedArgs(range, _) => range,
        // `ParseError` is `#[non_exhaustive]`, so a catch-all is required; a
        // variant added upstream degrades to a file-level location.
        _ => return None,
    };
    Some(usize::from(range.start()))
}

/// Resolve a byte `offset` into `content` to a 1-based `(line, column)`.
pub(super) fn line_col(content: &str, offset: usize) -> (usize, usize) {
    let mut line = 1;
    let mut column = 1;
    for (idx, ch) in content.char_indices() {
        if idx >= offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    (line, column)
}

/// Analyze one file's content, collecting catalog refs and the dependency
/// arguments it pulls in.
///
/// `root_attributes` are the lambda parameters treated as catalog root_attributes (e.g. `catalogs`).
/// When `file_dir` is `Some`, `import` calls forwarding a root are followed into
/// the imported file; `visited` maps each drained target file to the top-level
/// forwardings already scanned for it (see the drain below). `path` is the
/// file's canonical location, recorded in scan errors and used for verbose
/// reference reporting; the drain resolves import targets the same way, so one
/// file is named one way however it was reached. `root_origins` maps each root
/// to the top-level root it stands for — the identity map at the entry file,
/// and the composition of the forwarding chain in imported files.
/// `import_stack` holds the files this one was reached through, so the drain
/// can recognize a back-edge.
pub(super) fn analyze_file_at(
    content: &str,
    root_attributes: &HashSet<String>,
    file_dir: Option<&Path>,
    visited: &mut HashMap<PathBuf, HashSet<BTreeMap<String, AttrPath>>>,
    path: &CanonicalPath,
    root_origins: &BTreeMap<String, AttrPath>,
    import_stack: &[CanonicalPath],
) -> Result<FileInfo, ScanError> {
    debug!(file = %path.display(), "reading NEF expression");

    let root = parse_nix(content, path)?;

    // Dependency arguments come from the eventual package function: wrappers
    // around it (`let … in`, `with …;`, parentheses) do not change which
    // lambda NEF calls, so they are looked through.
    let mut dependency_arg_names = HashSet::new();
    if let Some(lambda) = top_level_lambda(&root)
        && let Some(rnix::ast::Param::Pattern(pat)) = lambda.param()
    {
        for entry in pat.pat_entries() {
            if let Some(ident) = entry.ident()
                && let Some(name) = ident.ident_token().map(|t| t.text().to_string())
                && !root_attributes.contains(name.as_str())
            {
                dependency_arg_names.insert(name);
            }
        }
    }

    // The parameter names the top-level lambda declares. Only declared
    // arguments are supplied when NEF calls the file (callPackage semantics),
    // so a root referenced without being declared can never resolve; that is
    // reported as [ScanError::UndeclaredRoot] after the walk. `None` fails
    // open: the check applies only to a plain top-level lambda, because a
    // wrapper's own bindings could satisfy names the check would call
    // undeclared, and the lenient seeding below is kept without it.
    let declared_params: Option<HashSet<String>> = match root.expr() {
        Some(ast::Expr::Lambda(lambda)) => match lambda.param() {
            Some(ast::Param::IdentParam(param)) => Some(
                param
                    .ident()
                    .as_ref()
                    .and_then(ident_name)
                    .into_iter()
                    .collect(),
            ),
            Some(ast::Param::Pattern(pat)) => Some(
                pat.pat_entries()
                    .filter_map(|entry| entry.ident().as_ref().and_then(ident_name))
                    .collect(),
            ),
            None => None,
        },
        _ => None,
    };

    // Each dependency argument resolves as a whole sibling package (single
    // component). Members selected on an argument add longer attr-paths, e.g.
    // `python3Packages.isdr-zk-client`, resolved as sibling attribute sets.
    let mut dependency_args: Vec<Vec<String>> = dependency_arg_names
        .iter()
        .map(|name| vec![name.clone()])
        .collect();
    collect_dependency_selections(root.syntax(), &dependency_arg_names, &mut dependency_args);

    let ctx = ScanCtx { path, content };
    let mut walker = Walker::new(
        root_attributes,
        declared_params.as_ref(),
        ctx.clone(),
        root_origins,
    );
    walker.walk_root(&root);
    let WalkResult {
        mut refs,
        pending_imports,
        first_root_use,
    } = walker.finish();

    // Imports are IO: the walker only records facts, the drain here reads and
    // recurses. Relative paths resolve against the importing file's directory.
    if let Some(dir) = file_dir {
        for pending in pending_imports {
            // Normalized so that a target which does not resolve still names a
            // clean path in the error below.
            let raw_target: PathBuf = dir.join(&pending.path).components().collect();
            // `import ./dir` means `./dir/default.nix`.
            let raw_target = if raw_target.is_dir() {
                raw_target.join("default.nix")
            } else {
                raw_target
            };
            let import_site = || ImportSite {
                file: path.to_path_buf(),
                position: line_col(content, pending.offset),
            };
            // The refs the imported file would contribute cannot be
            // discovered, so fail rather than silently under-lock — whether
            // the target resolves to nothing or cannot be read once it does.
            let target =
                CanonicalPath::new(&raw_target).map_err(|err| ScanError::UnreadableFile {
                    file: err.path,
                    source: err.err,
                    imported_from: Some(import_site()),
                })?;
            // A back-edge to a file already being analyzed would re-enter it
            // under the namespace this lap forwards, which is one component
            // deeper than the last. Following that explores instantiations no
            // evaluation reaches — the cycle is only ever entered once — and
            // the paths written there read as packages that do not exist. The
            // file's own refs were collected when it was first entered.
            if import_stack.contains(&target) {
                continue;
            }
            let imported_content =
                fs::read_to_string(&target).map_err(|source| ScanError::UnreadableFile {
                    file: target.to_path_buf(),
                    source,
                    imported_from: Some(import_site()),
                })?;
            // The child is scanned with its own parameter names as root_attributes;
            // its refs are rewritten back into the parent's namespace.
            let rewrites: BTreeMap<String, AttrPath> = match pending.arg {
                ImportArg::Set(forwards) => forwards,
                ImportArg::Whole(parent) => {
                    match top_ident_param(&imported_content, &target)? {
                        Some(param) => BTreeMap::from([(param, parent)]),
                        None => {
                            // A pattern parameter destructures the namespace into
                            // names the scanner cannot statically bind, so
                            // anything under it may be referenced: it escapes
                            // whole rather than being dropped.
                            warn!(
                                file = %target.display(),
                                namespace = %parent,
                                "imported file does not take the namespace as a plain parameter; locking the whole subtree",
                            );
                            refs.entry(parent.append_wildcard())
                                .or_insert_with(|| ctx.source_at(pending.offset));
                            continue;
                        },
                    }
                },
            };
            // The same file imported under a different forwarding contributes
            // different refs and is scanned again; only a repeat with the
            // same forwarding — including a true import cycle — is skipped.
            // The forwarding is composed down to the top-level root_attributes before
            // being stored: two chains whose immediate maps look identical can
            // still stand for different top-level root_attributes, and only an identical
            // composition contributes identical refs.
            let child_origins: BTreeMap<String, AttrPath> = rewrites
                .iter()
                .map(|(child, parent)| (child.clone(), rewrite_root(parent, root_origins)))
                .collect();
            if !visited
                .entry(target.to_path_buf())
                .or_default()
                .insert(child_origins.clone())
            {
                continue;
            }
            let child_root_attributes: HashSet<String> = rewrites.keys().cloned().collect();
            let import_dir = target.parent().map(Path::to_path_buf);
            let child_stack: Vec<CanonicalPath> =
                import_stack.iter().cloned().chain([path.clone()]).collect();
            let imported = analyze_file_at(
                &imported_content,
                &child_root_attributes,
                import_dir.as_deref(),
                visited,
                &target,
                &child_origins,
                &child_stack,
            )?;
            // The child's paths move into this file's namespace, keeping the
            // source they were found at so a path that cannot be locked is
            // still reported against the file that wrote it.
            for (child_path, source) in imported.refs {
                refs.entry(rewrite_root(&child_path, &rewrites))
                    .or_insert(source);
            }
        }
    }

    // With the refs complete (imports included), reject any that resolve
    // through a root the top-level lambda does not declare — they could never
    // evaluate. Roots are checked in sorted order for a deterministic error.
    if let Some(declared) = &declared_params {
        let mut undeclared: Vec<&String> = root_attributes
            .iter()
            .filter(|root| !declared.contains(root.as_str()))
            .collect();
        undeclared.sort();
        for root in undeclared {
            let referenced = refs
                .keys()
                .any(|path| path.root_name() == Some(root.as_str()));
            if referenced {
                return Err(ScanError::UndeclaredRoot {
                    root: root.clone(),
                    file: path.to_path_buf(),
                    position: first_root_use
                        .get(root)
                        .map(|&offset| line_col(content, offset)),
                });
            }
        }
    }

    Ok(FileInfo {
        refs,
        dependency_args,
    })
}

/// The identity `root_origins` map for an entry file, whose root_attributes are the
/// top-level root_attributes themselves (see [analyze_file_at]).
pub(super) fn identity_origins(root_attributes: &HashSet<String>) -> BTreeMap<String, AttrPath> {
    root_attributes
        .iter()
        .map(|root| (root.clone(), AttrPath::root(root)))
        .collect()
}

/// The root component of a dotted reference (`catalogs.a.b` → `catalogs`).
/// Collect the static attr-paths selected on dependency arguments.
///
/// For every `select` whose base identifier is a dependency argument in
/// `dependency_arg_names`, record `[arg, member…]` up to the first dynamic component.
/// These become sibling-attribute-set lookups when the package graph resolves
/// the dependency argument.
fn collect_dependency_selections(
    node: &rnix::SyntaxNode,
    dependency_arg_names: &HashSet<String>,
    out: &mut Vec<Vec<String>>,
) {
    if let Some(select) = ast::Select::cast(node.clone())
        && let Some(ast::Expr::Ident(base)) = select.expr()
        && let Some(base_name) = base.ident_token().map(|t| t.text().to_string())
        && dependency_arg_names.contains(&base_name)
    {
        let mut path = vec![base_name];
        if let Some(attrpath) = select.attrpath() {
            for attr in attrpath.attrs() {
                let Some(name) = attr_static_name(&attr) else {
                    break;
                };
                path.push(name);
            }
        }
        if path.len() > 1 {
            out.push(path);
        }
    }

    for child in node.children() {
        collect_dependency_selections(&child, dependency_arg_names, out);
    }
}

/// A name's meaning in the lexical environment threaded through the walk.
#[derive(Clone, Debug, PartialEq)]
enum Binding {
    /// The name resolves to a catalog attr-path: a root itself
    /// (`catalogs` = `Path(AttrPath::root("catalogs"))`) or an alias of one. A
    /// path ends in a wildcard when a dynamic component collapsed it.
    Path(AttrPath),
    /// The name resolves to one of several attr-paths (a conditional alias);
    /// every path is locked so the expression works whichever branch is
    /// taken.
    Paths(BTreeSet<AttrPath>),
    /// The name is bound to an attrset literal; selecting a member continues
    /// resolution with that member's binding. Members the scanner cannot
    /// model are absent.
    Set(Rc<HashMap<String, Binding>>),
    /// The name is bound to a lambda defined in this file, carrying its
    /// parameter names. Applying it to a namespace whose name the lambda
    /// binds is not an escape — the body was walked with that binding.
    Lambda(HashSet<String>),
    /// The name is bound to an unapplied `import <static-path>`; applying it
    /// follows the import like a direct `import <path> <arg>`.
    Import(String),
    /// The name is bound to something the scanner cannot model; selects on it
    /// produce no refs.
    Opaque,
}

/// Lexical environment: what each in-scope name is known to be.
///
/// Frames form a shared lexical parent chain so entering a nested scope
/// (`let`, `rec { }`, lambda, or nested attrset) never clones the outer map.
#[derive(Clone, Debug)]
struct Env {
    frame: Rc<EnvFrame>,
}

#[derive(Debug)]
struct EnvFrame {
    bindings: HashMap<String, Binding>,
    parent: Option<Rc<EnvFrame>>,
}

impl Env {
    fn from_bindings(bindings: HashMap<String, Binding>) -> Self {
        Self {
            frame: Rc::new(EnvFrame {
                bindings,
                parent: None,
            }),
        }
    }

    fn extend(&self, bindings: HashMap<String, Binding>) -> Self {
        if bindings.is_empty() {
            return self.clone();
        }
        Self {
            frame: Rc::new(EnvFrame {
                bindings,
                parent: Some(self.frame.clone()),
            }),
        }
    }

    fn get(&self, name: &str) -> Option<&Binding> {
        let mut current = Some(&self.frame);
        while let Some(frame) = current {
            if let Some(binding) = frame.bindings.get(name) {
                return Some(binding);
            }
            current = frame.parent.as_ref();
        }
        None
    }
}

/// Lexical lookup interface used during resolution: either a frozen [`Env`]
/// during AST walking, or an active [`ResolvingScope`] that records local
/// dependency reads during recursive-scope fixpoint resolution.
trait EnvLookup {
    fn lookup(&mut self, name: &str) -> Option<Binding>;
}

impl EnvLookup for &Env {
    fn lookup(&mut self, name: &str) -> Option<Binding> {
        self.get(name).cloned()
    }
}

struct ResolvingScope<'a> {
    local: &'a HashMap<String, Binding>,
    outer: &'a mut dyn EnvLookup,
    deps: &'a mut Vec<String>,
}

impl EnvLookup for ResolvingScope<'_> {
    fn lookup(&mut self, name: &str) -> Option<Binding> {
        if let Some(binding) = self.local.get(name) {
            self.deps.push(name.to_string());
            return Some(binding.clone());
        }
        self.outer.lookup(name)
    }
}

/// An `import <path> …` application forwarding catalog namespaces, recorded
/// by the walker and resolved by the IO drain loop in [analyze_file_at].
#[derive(Debug)]
struct PendingImport {
    /// Import path as written (relative paths resolve against the importing
    /// file's directory).
    path: String,
    /// How the imported file receives the catalog namespaces.
    arg: ImportArg,
    /// Byte offset of the import application, for locating an
    /// unreadable-target error.
    offset: usize,
}

/// The catalog-forwarding shape of an import's argument.
///
/// A forward carries a path, not just a root: `{ myorg = catalogs.myorg; }`
/// hands the child a catalog, and its refs come back under
/// `catalogs.myorg.…` rather than the child's own parameter name.
#[derive(Debug)]
enum ImportArg {
    /// An attrset argument: child parameter name → the parent path it is
    /// bound to (`{ inherit catalogs; }`, `{ cats = catalogs; }`).
    Set(BTreeMap<String, AttrPath>),
    /// The whole argument is a catalog path (`import ./h.nix catalogs`); the
    /// child's lambda parameter binds it.
    Whole(AttrPath),
}

/// What consumes an attrset appearing in value position, deciding which of
/// its entries are accounted for elsewhere rather than escaping as values
/// (see [Walker::walk_attrset]).
#[derive(Debug)]
enum AttrsetConsumer<'a> {
    /// Nothing: an ordinary value attrset.
    None,
    /// An `import` application: names forwarded into the imported file (per
    /// [Walker::import_forwards]) are scanned through it; a root-named entry
    /// that does not forward is warned about.
    Import(&'a BTreeMap<String, AttrPath>),
    /// A lambda defined in this file: an entry binding a root under a
    /// parameter of the same name was already walked in the body.
    Lambda(&'a HashSet<String>),
}

/// Syntax-tree walker threading the lexical environment.
///
/// The walker emits refs for use sites resolved through the environment
/// (selects, `inherit (…)`, `with`, `getAttr`) and records `import`
/// applications as [PendingImport] facts; it performs no IO itself.
struct Walker<'a> {
    root_attributes: &'a HashSet<String>,
    /// The top-level lambda's parameter names; `None` when the file's shape
    /// hides them (see the declaration check in [analyze_file_at]).
    declared_params: Option<&'a HashSet<String>>,
    ctx: ScanCtx<'a>,
    /// Each root this file knows mapped to the top-level path it stands for.
    /// A file scanned through a forwarded namespace writes paths shortened by
    /// the prefix it was handed, so depth is judged against where a path will
    /// end up rather than how it reads here.
    root_origins: &'a BTreeMap<String, AttrPath>,
    /// Paths reached, each with where it was first found. Not [CatalogRef]s:
    /// the walk stays infallible, and lockability is decided once the graph
    /// has every path in the top-level namespace.
    refs: BTreeMap<AttrPath, RefSource>,
    pending_imports: Vec<PendingImport>,
    /// Byte offset of the first use of each root, for locating an
    /// undeclared-root error after the walk.
    first_root_use: HashMap<String, usize>,
}

/// What [Walker::finish] hands back to the IO drain in [analyze_file_at].
struct WalkResult {
    refs: BTreeMap<AttrPath, RefSource>,
    pending_imports: Vec<PendingImport>,
    first_root_use: HashMap<String, usize>,
}

impl<'a> Walker<'a> {
    /// Create a walker over `root_attributes` with empty results. [Self::walk_root]
    /// performs the walk and [Self::finish] extracts the collected facts.
    fn new(
        root_attributes: &'a HashSet<String>,
        declared_params: Option<&'a HashSet<String>>,
        ctx: ScanCtx<'a>,
        root_origins: &'a BTreeMap<String, AttrPath>,
    ) -> Self {
        Self {
            root_attributes,
            declared_params,
            ctx,
            root_origins,
            refs: BTreeMap::new(),
            pending_imports: Vec::new(),
            first_root_use: HashMap::new(),
        }
    }

    /// Whether a path reaches a package once it is back in the top-level
    /// namespace, which is the depth that decides both widening and, later,
    /// lockability.
    fn reaches_package(&self, path: &AttrPath) -> bool {
        reaches_package(&rewrite_root(path, self.root_origins))
    }

    /// Walk the file's top-level expression, seeding the environment with the
    /// catalog root_attributes. Lambda parameters — including the top-level package
    /// function's — keep root-named names rooted and shadow everything else
    /// (see [Self::walk_lambda]).
    fn walk_root(&mut self, root: &rnix::Root) {
        let env = Env::from_bindings(
            self.root_attributes
                .iter()
                .map(|root| (root.clone(), Binding::Path(AttrPath::root(root))))
                .collect(),
        );
        if let Some(expr) = root.expr() {
            self.walk(expr.syntax(), &env);
        }
    }

    /// Consume the walker, returning its collected facts for the IO drain in
    /// [analyze_file_at].
    fn finish(self) -> WalkResult {
        WalkResult {
            refs: self.refs,
            pending_imports: self.pending_imports,
            first_root_use: self.first_root_use,
        }
    }

    /// Record the path a use site resolves to, and where it was found.
    /// Whether it can be locked is decided once forwarding has put it in the
    /// top-level namespace, so nothing is rejected here.
    fn emit(&mut self, offset: usize, path: AttrPath) {
        self.note_root_use(offset, &path);
        self.ctx.report(offset, &path.to_string());
        self.refs
            .entry(path)
            .or_insert_with(|| self.ctx.source_at(offset));
    }

    /// Record where the root a path is rooted at was first used.
    fn note_root_use(&mut self, offset: usize, path: &AttrPath) {
        let Some(root) = path.root_name() else {
            return;
        };
        if !self.first_root_use.contains_key(root) {
            self.first_root_use.insert(root.to_string(), offset);
        }
    }

    fn walk(&mut self, node: &rnix::SyntaxNode, env: &Env) {
        if let Some(attrpath) = ast::Attrpath::cast(node.clone()) {
            // Reached generically from attrset keys and `?` operands: only the
            // dynamic components are expressions, static names are not uses.
            return self.walk_attrpath_dynamics(&attrpath, env);
        }
        if let Some(inherit) = ast::Inherit::cast(node.clone()) {
            return self.walk_value_inherit(&inherit, &AttrsetConsumer::None, env);
        }
        let Some(expr) = ast::Expr::cast(node.clone()) else {
            return self.walk_children(node, env);
        };
        match expr {
            ast::Expr::Lambda(lambda) => self.walk_lambda(&lambda, env),
            ast::Expr::LetIn(let_in) => self.walk_let_in(&let_in, env),
            ast::Expr::With(with_expr) => self.walk_with(&with_expr, env),
            // `rec { }` scopes like `let` — members see each other — but a
            // set reached here is in value position, so its entries escape
            // like a plain set's; alias suppression only applies where the
            // set is consumed as a binding (see [Self::walk_binding_rhs]).
            ast::Expr::AttrSet(attrset) if attrset.rec_token().is_some() => {
                let inner = recursive_scope_env(&attrset, env);
                self.walk_attrset(&attrset, &AttrsetConsumer::None, &inner);
            },
            ast::Expr::AttrSet(attrset) => self.walk_attrset(&attrset, &AttrsetConsumer::None, env),
            ast::Expr::Apply(apply) => self.walk_apply(&apply, env),
            ast::Expr::Select(select) => self.walk_select(&select, env),
            ast::Expr::Ident(ident) => self.walk_ident(&ident, env),
            _ => self.walk_children(node, env),
        }
    }

    fn walk_children(&mut self, node: &rnix::SyntaxNode, env: &Env) {
        for child in node.children() {
            self.walk(&child, env);
        }
    }

    /// A bare ident in a value position: using an alias uses the package(s)
    /// it names.
    fn walk_ident(&mut self, ident: &ast::Ident, env: &Env) {
        let Some(name) = ident_name(ident) else {
            return;
        };
        let Some(binding) = env.get(&name) else {
            return;
        };
        self.emit_value_binding(offset_of(ident.syntax()), binding);
    }

    /// Emit the refs for a binding used as a plain value. An alias emits its
    /// paths; a modeled set escaping into unknown code emits every path
    /// reachable through its members.
    fn emit_value_binding(&mut self, offset: usize, binding: &Binding) {
        let paths = escaping_paths_of(binding);
        if !paths.is_empty() {
            self.emit_value_paths(offset, paths);
        }
    }

    /// Emit refs for paths used as plain values (bare idents, from-less
    /// inherits). A package-deep path is an exact ref; a whole catalog or the
    /// root escaping into unknown code widens to a sentinel, since anything
    /// under it may be accessed.
    fn emit_value_paths(&mut self, offset: usize, paths: BTreeSet<AttrPath>) {
        for path in paths {
            if self.reaches_package(&path) {
                self.emit(offset, path);
                continue;
            }
            // Whether widening over-locks or reaches nothing at all is a
            // question about the finished reference, which the graph answers
            // once every path is back in the top-level namespace.
            self.emit(offset, path.append_wildcard());
        }
    }

    /// [Self::emit_value_paths] restricted to package-deep paths, for
    /// positions where shallow paths are consumed rather than escaping.
    fn emit_deep_paths(&mut self, offset: usize, paths: BTreeSet<AttrPath>) {
        for path in paths {
            if self.reaches_package(&path) {
                self.emit(offset, path);
            }
        }
    }

    /// A path that stops short of a package, widened so it names everything
    /// under itself instead. Already-deep paths are returned unchanged.
    fn widen_to_package(&self, path: AttrPath) -> AttrPath {
        match self.reaches_package(&path) {
            true => path,
            false => path.append_wildcard(),
        }
    }

    /// Lambda parameters shadow the outer scope. A parameter named like a
    /// receivable catalog root keeps its root meaning (see
    /// [Self::param_binding]): such lambdas are (almost always) applied to
    /// the namespace itself, and assuming so can only produce spurious refs
    /// that fail loudly, while assuming the opposite drops real refs
    /// silently. Every other parameter is opaque — the scanner cannot know
    /// what it will be applied to.
    fn walk_lambda(&mut self, lambda: &ast::Lambda, env: &Env) {
        let mut bindings = HashMap::new();
        match lambda.param() {
            Some(ast::Param::IdentParam(param)) => {
                if let Some(name) = param.ident().as_ref().and_then(ident_name) {
                    let binding = self.param_binding(&name);
                    bindings.insert(name, binding);
                }
            },
            Some(ast::Param::Pattern(pat)) => {
                for entry in pat.pat_entries() {
                    if let Some(name) = entry.ident().as_ref().and_then(ident_name) {
                        let binding = self.param_binding(&name);
                        bindings.insert(name, binding);
                    }
                }
                // The @-name is the whole argument set: members named in the
                // pattern resolve like the parameters themselves, so
                // `args.catalogs.<org>…` stays rooted.
                if let Some(name) = pat
                    .pat_bind()
                    .and_then(|bind| bind.ident())
                    .as_ref()
                    .and_then(ident_name)
                {
                    let members: HashMap<String, Binding> = pat
                        .pat_entries()
                        .filter_map(|entry| entry.ident().as_ref().and_then(ident_name))
                        .map(|entry_name| {
                            let binding = self.param_binding(&entry_name);
                            (entry_name, binding)
                        })
                        .collect();
                    bindings.insert(name, Binding::Set(Rc::new(members)));
                }
                let inner = env.extend(bindings);
                for entry in pat.pat_entries() {
                    if let Some(default) = entry.default() {
                        self.walk(default.syntax(), &inner);
                    }
                }
                if let Some(body) = lambda.body() {
                    self.walk(body.syntax(), &inner);
                }
                return;
            },
            None => {},
        }
        let inner = env.extend(bindings);
        if let Some(body) = lambda.body() {
            self.walk(body.syntax(), &inner);
        }
    }

    /// What a lambda parameter of this name means (see [Self::walk_lambda]).
    ///
    /// A root-named parameter keeps its root meaning only when the file's
    /// top level can receive that root: a root the file never declares
    /// cannot flow to an inner lambda, so there the name is just a name.
    /// An unrecognized top-level shape fails open and keeps the heuristic.
    fn param_binding(&self, name: &str) -> Binding {
        let receivable = self
            .declared_params
            .is_none_or(|declared| declared.contains(name));
        if receivable && self.root_attributes.contains(name) {
            Binding::Path(AttrPath::root(name))
        } else {
            Binding::Opaque
        }
    }

    fn walk_let_in(&mut self, let_in: &ast::LetIn, env: &Env) {
        let inner = recursive_scope_env(let_in, env);
        self.walk_binding_entries(let_in, &inner);
        if let Some(body) = let_in.body() {
            self.walk(body.syntax(), &inner);
        }
    }

    /// Walk the entries of a binding scope (`let`, `rec { }`, or an attrset
    /// literal consumed as a binding): an entry that models as a binding
    /// walks in binding mode (see [Self::walk_binding_rhs]), everything else
    /// is a value position.
    fn walk_binding_entries(&mut self, scope: &impl HasEntry, env: &Env) {
        for entry in scope.attrpath_values() {
            let attrs: Vec<ast::Attr> = entry
                .attrpath()
                .map(|attrpath| attrpath.attrs().collect())
                .unwrap_or_default();
            if let Some(attrpath) = entry.attrpath() {
                self.walk_attrpath_dynamics(&attrpath, env);
            }
            let Some(value) = entry.value() else { continue };
            let consumed = attrs.len() == 1
                && attrs.first().and_then(attr_static_name).is_some()
                && can_resolve_binding(&value, env);
            if consumed {
                self.walk_binding_rhs(&value, env);
            } else {
                self.walk(value.syntax(), env);
            }
        }
        for inherit in scope.inherits() {
            self.walk_binding_inherit(&inherit, env);
        }
    }

    /// `inherit (<source>) a b c;` in a binding scope (`let`, `rec { }`,
    /// consumed set literal) — each name only becomes an alias (use sites
    /// drive the refs, like an alias binding's RHS: only package-deep
    /// members are refs of their own). A dynamic name collapses to a sentinel
    /// at the source. A from-less `inherit x;` only rebinds the outer name.
    fn walk_binding_inherit(&mut self, inherit: &ast::Inherit, env: &Env) {
        let Some(from_expr) = inherit.from().and_then(|from| from.expr()) else {
            return;
        };
        let Some(source) = resolve_expr_binding(&from_expr, env) else {
            self.walk(from_expr.syntax(), env);
            return;
        };
        self.walk_consumed_source(&from_expr, env);
        match paths_of(source.clone()) {
            Some(bases) => {
                for attr in inherit.attrs() {
                    let name = attr_static_name(&attr);
                    let paths: BTreeSet<AttrPath> = bases
                        .iter()
                        .cloned()
                        .map(|base| match &name {
                            Some(name) => base.append_attribute(name),
                            None => base.append_wildcard(),
                        })
                        .collect();
                    self.emit_deep_paths(offset_of(attr.syntax()), paths);
                }
            },
            None => {
                for attr in inherit.attrs() {
                    let paths = attr_static_name(&attr)
                        .and_then(|name| member_binding(&source, &name))
                        .and_then(paths_of);
                    if let Some(paths) = paths {
                        self.emit_deep_paths(offset_of(attr.syntax()), paths);
                    }
                }
            },
        }
    }

    /// Walk an attrset in value position. An entry the `consumer` accounts
    /// for elsewhere is consumed — it is not an escape — and every other
    /// entry is an ordinary value position.
    fn walk_attrset(&mut self, attrset: &ast::AttrSet, consumer: &AttrsetConsumer, env: &Env) {
        for entry in attrset.attrpath_values() {
            if let Some(attrpath) = entry.attrpath() {
                self.walk_attrpath_dynamics(&attrpath, env);
            }
            let Some(value) = entry.value() else { continue };
            let attrs: Vec<ast::Attr> = entry
                .attrpath()
                .map(|attrpath| attrpath.attrs().collect())
                .unwrap_or_default();
            let name = (attrs.len() == 1)
                .then(|| attrs.first().and_then(attr_static_name))
                .flatten();
            if let Some(name) = &name {
                let binding = resolve_expr_binding(&value, env);
                if self.consumed_by(consumer, name, binding.as_ref()) {
                    self.walk_consumed_source(&value, env);
                    continue;
                }
                self.warn_unforwarded_root(consumer, name, || {
                    entry
                        .attrpath()
                        .map(|attrpath| offset_of(attrpath.syntax()))
                        .unwrap_or_else(|| offset_of(value.syntax()))
                });
            }
            self.walk(value.syntax(), env);
        }
        for inherit in attrset.inherits() {
            self.walk_value_inherit(&inherit, consumer, env);
        }
    }

    /// One `inherit` inside a value attrset: each name not consumed by the
    /// `consumer` is a value use of the inherited binding.
    fn walk_value_inherit(
        &mut self,
        inherit: &ast::Inherit,
        consumer: &AttrsetConsumer,
        env: &Env,
    ) {
        let from_expr = inherit.from().and_then(|from| from.expr());
        let from_binding = from_expr
            .as_ref()
            .and_then(|from_expr| resolve_expr_binding(from_expr, env));
        if let Some(from_expr) = &from_expr {
            match &from_binding {
                Some(_) => self.walk_consumed_source(from_expr, env),
                None => self.walk(from_expr.syntax(), env),
            }
        }
        for attr in inherit.attrs() {
            let offset = offset_of(attr.syntax());
            let Some(name) = attr_static_name(&attr) else {
                // A dynamic name is unknown until evaluated, so the source
                // collapses to a sentinel.
                if let Some(source) = &from_binding {
                    let paths: BTreeSet<AttrPath> = escaping_paths_of(source)
                        .into_iter()
                        .map(AttrPath::append_wildcard)
                        .collect();
                    self.emit_value_paths(offset, paths);
                }
                continue;
            };
            let binding = match (from_expr.is_some(), &from_binding) {
                (false, _) => env.get(&name).cloned(),
                (true, Some(source)) => member_binding(source, &name),
                (true, None) => None,
            };
            if self.consumed_by(consumer, &name, binding.as_ref()) {
                continue;
            }
            self.warn_unforwarded_root(consumer, &name, || offset);
            if let Some(binding) = binding {
                self.emit_value_binding(offset, &binding);
            }
        }
    }

    /// Whether the `consumer` accounts for binding `name` to `binding`
    /// elsewhere, making the entry a consumed forward rather than a value.
    fn consumed_by(
        &self,
        consumer: &AttrsetConsumer,
        name: &str,
        binding: Option<&Binding>,
    ) -> bool {
        match consumer {
            AttrsetConsumer::None => false,
            AttrsetConsumer::Import(forwards) => forwards.contains_key(name),
            AttrsetConsumer::Lambda(params) => {
                params.contains(name)
                    && self.root_attributes.contains(name)
                    && matches!(binding, Some(Binding::Path(path))
                        if path.len() == 1 && path.root_name() == Some(name))
            },
        }
    }

    /// Warn when an import argument names a root without forwarding it — the
    /// imported file is not scanned through that name.
    fn warn_unforwarded_root(
        &self,
        consumer: &AttrsetConsumer,
        name: &str,
        offset: impl FnOnce() -> usize,
    ) {
        if matches!(consumer, AttrsetConsumer::Import(_)) && self.root_attributes.contains(name) {
            self.ctx.warn_unfollowed_import(offset(), name);
        }
    }

    fn walk_with(&mut self, with_expr: &ast::With, env: &Env) {
        if let Some(ns) = with_expr.namespace()
            && let Some(paths) = resolve_expr_paths(&ns, env)
        {
            // `with` puts every name under the namespace in scope without
            // naming any, so the whole subtree is reachable.
            for path in paths {
                self.emit(offset_of(with_expr.syntax()), path.append_wildcard());
            }
            self.walk_consumed_source(&ns, env);
            if let Some(body) = with_expr.body() {
                self.walk(body.syntax(), env);
            }
            return;
        }
        for child in with_expr.syntax().children() {
            self.walk(&child, env);
        }
    }

    fn walk_apply(&mut self, apply: &ast::Apply, env: &Env) {
        // `getAttr <key> <target>`: the resolved target is consumed, the key
        // subexpression is still scanned for refs of its own.
        if let Some(inner) = inner_apply(apply)
            && inner.lambda().is_some_and(|f| is_get_attr_fn(&f))
            && let Some(target) = apply.argument()
            && let Some(target_paths) = resolve_expr_paths(&target, env)
        {
            let key = inner.argument();
            for target_path in target_paths {
                let path = match key.as_ref().and_then(static_str) {
                    Some(key) => target_path.append_attribute(key),
                    None => target_path.append_wildcard(),
                };
                // A static key can still land on a catalog, which reaches
                // nothing on its own, so it widens.
                self.emit(offset_of(apply.syntax()), self.widen_to_package(path));
            }
            self.walk_consumed_source(&target, env);
            if let Some(key) = key {
                self.walk(key.syntax(), env);
            }
            return;
        }
        match extract_import(apply) {
            Some((Some(path), arg)) => {
                if self.apply_import(offset_of(apply.syntax()), path, &arg, env) {
                    return;
                }
            },
            // A dynamic import path cannot be followed; when the argument
            // would forward a namespace, say so rather than failing silently
            // (the argument then escapes analysis as a value below).
            Some((None, arg)) if self.forwards_any_namespace(&arg, env) => {
                self.ctx.warn_dynamic_import(offset_of(apply.syntax()));
            },
            Some((None, _)) | None => {},
        }
        if let Some(fn_expr) = apply.lambda() {
            match resolve_expr_binding(&fn_expr, env) {
                // Applying a let-bound `import ./file` follows the import
                // like a direct application.
                Some(Binding::Import(path)) => {
                    if let Some(argument) = apply.argument()
                        && self.apply_import(offset_of(apply.syntax()), path, &argument, env)
                    {
                        self.walk_consumed_source(&fn_expr, env);
                        return;
                    }
                },
                // Applying a lambda defined in this file: an argument that
                // binds a root under the parameter name the lambda declares
                // for it was already accounted for when the body was walked,
                // so it is consumed rather than escaping.
                Some(Binding::Lambda(params)) => {
                    self.walk_consumed_source(&fn_expr, env);
                    if let Some(argument) = apply.argument() {
                        self.walk_known_lambda_arg(&argument, &params, env);
                    }
                    return;
                },
                _ => {},
            }
        }
        for child in apply.syntax().children() {
            self.walk(&child, env);
        }
    }

    /// Handle the application of `import <path>` to `arg` — direct or through
    /// a bound name. Records the pending import and consumes the argument
    /// when its forwarding shape is recognized; returns whether it was.
    /// `offset` is the import application's byte offset, for locating a drain
    /// failure at the import site.
    fn apply_import(&mut self, offset: usize, path: String, arg: &ast::Expr, env: &Env) -> bool {
        match arg {
            ast::Expr::AttrSet(attrset) => {
                let forwards = self.import_forwards(attrset, env);
                self.walk_attrset(attrset, &AttrsetConsumer::Import(&forwards), env);
                if !forwards.is_empty() {
                    // Forwarding is a use of each parent root: refs surfacing
                    // from the import trace back to this argument.
                    let arg_offset = offset_of(attrset.syntax());
                    for parent in forwards.values() {
                        self.note_root_use(arg_offset, parent);
                    }
                    self.pending_imports.push(PendingImport {
                        path,
                        arg: ImportArg::Set(forwards),
                        offset,
                    });
                }
                true
            },
            other => {
                // `import ./h.nix catalogs` — the namespace itself is the
                // argument, consumed by following the import.
                let Some(Binding::Path(parent)) = resolve_expr_binding(other, env) else {
                    return false;
                };
                if self.reaches_package(&parent) {
                    return false;
                }
                self.note_root_use(offset_of(other.syntax()), &parent);
                self.pending_imports.push(PendingImport {
                    path,
                    arg: ImportArg::Whole(parent),
                    offset,
                });
                true
            },
        }
    }

    /// Walk the argument of an application whose callee is a known lambda
    /// with parameter names `params`. A binding is covered — and therefore
    /// consumed — when the lambda body saw the same root under the same name;
    /// everything else is an ordinary value position.
    fn walk_known_lambda_arg(&mut self, argument: &ast::Expr, params: &HashSet<String>, env: &Env) {
        let consumer = AttrsetConsumer::Lambda(params);
        match argument {
            // `mkPkg catalogs` where the lambda's plain parameter is the
            // root's own name.
            ast::Expr::Ident(ident) => {
                if let Some(name) = ident_name(ident) {
                    if self.consumed_by(&consumer, &name, env.get(&name)) {
                        return;
                    }
                    // A modeled set passed whole (`mkPkg args`): members the
                    // lambda binds under the same root name were walked in
                    // the body; only the rest escapes.
                    if let Some(Binding::Set(members)) = env.get(&name) {
                        let uncovered: BTreeSet<AttrPath> = members
                            .iter()
                            .filter(|(member, binding)| {
                                !self.consumed_by(&consumer, member, Some(binding))
                            })
                            .flat_map(|(_, binding)| escaping_paths_of(binding))
                            .collect();
                        if !uncovered.is_empty() {
                            self.emit_value_paths(offset_of(ident.syntax()), uncovered);
                        }
                        return;
                    }
                }
                self.walk(argument.syntax(), env);
            },
            ast::Expr::AttrSet(attrset) => {
                if attrset.rec_token().is_some() {
                    let scope = recursive_scope_env(attrset, env);
                    self.walk_attrset(attrset, &consumer, &scope);
                } else {
                    self.walk_attrset(attrset, &consumer, env);
                }
            },
            other => self.walk(other.syntax(), env),
        }
    }

    /// Whether an import argument would forward a namespace, were the import
    /// followable. Asks the same question as [Self::import_forwards], so the
    /// warning fires exactly where following would have scanned through.
    fn forwards_any_namespace(&self, arg: &ast::Expr, env: &Env) -> bool {
        match arg {
            ast::Expr::AttrSet(attrset) => {
                attrset.attrpath_values().any(|entry| {
                    entry
                        .value()
                        .and_then(|value| resolve_expr_binding(&value, env))
                        .is_some_and(|binding| self.is_forwardable(&binding))
                }) || attrset.inherits().any(|inherit| {
                    inherit.from().is_none()
                        && inherit.attrs().any(|attr| {
                            attr_static_name(&attr)
                                .and_then(|name| env.get(&name))
                                .is_some_and(|binding| self.is_forwardable(binding))
                        })
                })
            },
            other => resolve_expr_binding(other, env)
                .is_some_and(|binding| self.is_forwardable(&binding)),
        }
    }

    /// Whether a binding forwards a namespace rather than a package.
    fn is_forwardable(&self, binding: &Binding) -> bool {
        matches!(binding, Binding::Path(path) if !self.reaches_package(path))
    }

    /// Resolve which names an import's argument attrset forwards a whole
    /// root under (`inherit catalogs;`, `catalogs = catalogs;`,
    /// `cats = catalogs;`). A binding that *names* a root but is bound to
    /// something else is not forwarded; [Self::walk_import_arg] warns about
    /// it — the imported file will not be scanned through it.
    fn import_forwards(&self, arg: &ast::AttrSet, env: &Env) -> BTreeMap<String, AttrPath> {
        let mut forwards = BTreeMap::new();
        for entry in arg.attrpath_values() {
            let Some(attrpath) = entry.attrpath() else {
                continue;
            };
            let attrs: Vec<ast::Attr> = attrpath.attrs().collect();
            if attrs.len() != 1 {
                continue;
            }
            let Some(name) = attrs.first().and_then(attr_static_name) else {
                continue;
            };
            let Some(value) = entry.value() else { continue };
            if let Some(Binding::Path(path)) = resolve_expr_binding(&value, env)
                && !self.reaches_package(&path)
            {
                forwards.insert(name, path);
            }
        }
        for inherit in arg.inherits() {
            let from_binding = inherit
                .from()
                .and_then(|from| from.expr())
                .and_then(|from_expr| resolve_expr_binding(&from_expr, env));
            for attr in inherit.attrs() {
                let Some(name) = attr_static_name(&attr) else {
                    continue;
                };
                let binding = match (inherit.from().is_some(), &from_binding) {
                    (false, _) => env.get(&name).cloned(),
                    (true, Some(Binding::Set(members))) => members.get(&name).cloned(),
                    (true, _) => None,
                };
                if let Some(Binding::Path(path)) = binding
                    && !self.reaches_package(&path)
                {
                    forwards.insert(name, path);
                }
            }
        }
        forwards
    }

    fn walk_select(&mut self, select: &ast::Select, env: &Env) {
        match resolve_expr_binding(&ast::Expr::Select(select.clone()), env) {
            Some(binding) => {
                match paths_of(binding.clone()) {
                    Some(paths) => {
                        // A select can land on a catalog, which reaches
                        // nothing on its own, so it widens.
                        for path in paths {
                            self.emit(offset_of(select.syntax()), self.widen_to_package(path));
                        }
                    },
                    // The select reaches a modeled set (`t.sub`) used as a
                    // value: its members escape.
                    None => self.emit_value_binding(offset_of(select.syntax()), &binding),
                }
                if let Some(base) = select.expr() {
                    self.walk_consumed_source(&base, env);
                }
            },
            None => self.walk_unresolved_select(select, env),
        }
        self.walk_select_parts(select, env);
    }

    /// Walk a select whose path did not resolve. A base that is a modeled
    /// set is consumed when the path is static — selecting an unknown member
    /// cannot leak the other members — while a dynamic component may select
    /// any member, so the set's paths escape (collapsed). Any other base is
    /// an ordinary value position.
    fn walk_unresolved_select(&mut self, select: &ast::Select, env: &Env) {
        let Some(base) = select.expr() else { return };
        match resolve_expr_binding(&base, env) {
            Some(binding @ Binding::Set(_)) => {
                let dynamic = select.attrpath().is_some_and(|attrpath| {
                    attrpath
                        .attrs()
                        .any(|attr| attr_static_name(&attr).is_none())
                });
                if dynamic {
                    let paths: BTreeSet<AttrPath> = escaping_paths_of(&binding)
                        .into_iter()
                        .map(AttrPath::append_wildcard)
                        .collect();
                    if !paths.is_empty() {
                        self.emit_value_paths(offset_of(select.syntax()), paths);
                    }
                }
                self.walk_consumed_source(&base, env);
            },
            _ => self.walk(base.syntax(), env),
        }
    }

    /// Scan the non-consumed subtrees of a select: dynamic attr components and
    /// the `or` default.
    fn walk_select_parts(&mut self, select: &ast::Select, env: &Env) {
        if let Some(attrpath) = select.attrpath() {
            self.walk_attrpath_dynamics(&attrpath, env);
        }
        if let Some(default) = select.default_expr() {
            self.walk(default.syntax(), env);
        }
    }

    /// A resolved (consumed) source expression — an inherit source, `with`
    /// namespace, `getAttr` target, or select base — may still contain
    /// dynamic components with refs of their own
    /// (`inherit (catalogs.${catalogs.a.name}) x;`); scan those.
    fn walk_consumed_source(&mut self, expr: &ast::Expr, env: &Env) {
        match expr {
            ast::Expr::Select(select) => {
                if let Some(base) = select.expr() {
                    self.walk_consumed_source(&base, env);
                }
                self.walk_select_parts(select, env);
            },
            ast::Expr::Paren(paren) => {
                if let Some(inner) = paren.expr() {
                    self.walk_consumed_source(&inner, env);
                }
            },
            _ => {},
        }
    }

    /// Walk the right-hand side of a binding consumed as a catalog alias.
    ///
    /// A deep RHS (two or more components past the root) is a package ref of
    /// its own and still emits; a catalog-level RHS is suppressed entirely —
    /// it only defines the alias, and the alias's use sites drive the refs.
    fn walk_binding_rhs(&mut self, value: &ast::Expr, env: &Env) {
        match value {
            ast::Expr::Select(select) => {
                match resolve_select_paths(select, env) {
                    Some(paths) => {
                        for path in paths {
                            if path.len() >= 3 {
                                self.emit(offset_of(select.syntax()), path);
                            }
                        }
                        if let Some(base) = select.expr() {
                            self.walk_consumed_source(&base, env);
                        }
                    },
                    None => self.walk_unresolved_select(select, env),
                }
                self.walk_select_parts(select, env);
            },
            // Branches of a conditional alias are themselves binding
            // positions; the condition is an ordinary value.
            ast::Expr::IfElse(if_else) => {
                if let Some(condition) = if_else.condition() {
                    self.walk(condition.syntax(), env);
                }
                for branch in [if_else.body(), if_else.else_body()].into_iter().flatten() {
                    self.walk_binding_rhs(&branch, env);
                }
            },
            ast::Expr::Ident(_) => {},
            ast::Expr::Paren(paren) => {
                if let Some(inner) = paren.expr() {
                    self.walk_binding_rhs(&inner, env);
                }
            },
            // An attrset literal consumed as a binding: its members follow
            // the binding policy too (`s = { org = catalogs.myorg; }` only
            // defines aliases reachable through `s`).
            ast::Expr::AttrSet(attrset) => {
                if attrset.rec_token().is_some() {
                    let scope = recursive_scope_env(attrset, env);
                    self.walk_binding_entries(attrset, &scope);
                } else {
                    self.walk_binding_entries(attrset, env);
                }
            },
            _ => self.walk(value.syntax(), env),
        }
    }

    /// Scan the expression components of an attr path: dynamic attrs and
    /// string interpolations. Static names are not value uses.
    fn walk_attrpath_dynamics(&mut self, attrpath: &ast::Attrpath, env: &Env) {
        for attr in attrpath.attrs() {
            match attr {
                ast::Attr::Dynamic(dynamic) => {
                    if let Some(expr) = dynamic.expr() {
                        self.walk(expr.syntax(), env);
                    }
                },
                ast::Attr::Str(s) => self.walk(s.syntax(), env),
                ast::Attr::Ident(_) => {},
            }
        }
    }
}

/// Environment for a recursive binding scope: `let … in` or `rec { }`.
///
/// Every bound name shadows the outer scope. Both constructs are recursive,
/// so bindings that alias catalog paths are resolved to a fixpoint: a pass
/// may enable another binding regardless of source order, and names that
/// never resolve stay opaque (which is what makes `let catalogs = …;` shadow
/// a root).
fn recursive_scope_env(scope: &impl HasEntry, outer: &Env) -> Env {
    let mut lookup = outer;
    outer.extend(resolve_recursive_scope(scope, &mut lookup))
}

enum ScopeItem {
    Value {
        name: String,
        expr: ast::Expr,
    },
    Inherit {
        from_expr: ast::Expr,
        names: Vec<String>,
    },
}

/// Resolve all bindings of a recursive scope (`let … in` or `rec { }`) into a
/// local frame without cloning `outer`, tracking per-binding local dependencies
/// so later passes only re-evaluate bindings whose inputs changed.
fn resolve_recursive_scope(
    scope: &impl HasEntry,
    outer: &mut dyn EnvLookup,
) -> HashMap<String, Binding> {
    let mut local: HashMap<String, Binding> = HashMap::new();
    let mut items: Vec<ScopeItem> = Vec::new();
    let mut value_count = 0;

    for entry in scope.attrpath_values() {
        let Some(attrpath) = entry.attrpath() else {
            continue;
        };
        let mut attrs = attrpath.attrs();
        let Some(first_attr) = attrs.next() else {
            continue;
        };
        let Some(name) = attr_static_name(&first_attr) else {
            continue;
        };
        let is_single = attrs.next().is_none();
        local.insert(name.clone(), Binding::Opaque);
        if is_single && let Some(value) = entry.value() {
            value_count += 1;
            items.push(ScopeItem::Value { name, expr: value });
        }
    }

    let mut inherit_count = 0;
    for inherit in scope.inherits() {
        let from_expr = inherit.from().and_then(|from| from.expr());
        let mut inherit_names = Vec::new();
        for attr in inherit.attrs() {
            inherit_count += 1;
            let Some(name) = attr_static_name(&attr) else {
                continue;
            };
            // `inherit x;` (no source) rebinds the outer x under the same name.
            let binding = match &from_expr {
                None => outer.lookup(&name).unwrap_or(Binding::Opaque),
                Some(_) => Binding::Opaque,
            };
            local.insert(name.clone(), binding);
            if from_expr.is_some() {
                inherit_names.push(name);
            }
        }
        if let Some(from_expr) = from_expr
            && !inherit_names.is_empty()
        {
            items.push(ScopeItem::Inherit {
                from_expr,
                names: inherit_names,
            });
        }
    }

    // Re-evaluate only bindings whose local dependencies changed on a prior
    // pass (pass 0 evaluates every binding to discover its dependencies). A
    // self-referential binding (`a = if c then a.sub else catalogs.x`) could
    // otherwise grow its path set forever, so passes remain capped at the
    // number of bindings — enough for any acyclic reference chain to settle.
    let max_passes = value_count + inherit_count + 1;
    let mut dependents: HashMap<String, Vec<usize>> = HashMap::new();
    let mut registered_deps: Vec<HashSet<String>> = vec![HashSet::new(); items.len()];
    let mut current_dirty: Vec<usize> = (0..items.len()).collect();
    let mut in_current_dirty: Vec<bool> = vec![true; items.len()];
    let mut next_dirty: Vec<usize> = Vec::new();
    let mut next_dirty_flags: Vec<bool> = vec![false; items.len()];
    let mut item_deps: Vec<String> = Vec::new();
    let mut inherit_updates: Vec<(String, Binding)> = Vec::new();

    for _ in 0..max_passes {
        if current_dirty.is_empty() {
            break;
        }
        for &idx in &current_dirty {
            item_deps.clear();
            let value_update = {
                let mut lookup = ResolvingScope {
                    local: &local,
                    outer,
                    deps: &mut item_deps,
                };
                match &items[idx] {
                    ScopeItem::Value { name, expr } => resolve_binding_with(expr, &mut lookup)
                        .filter(|binding| local.get(name) != Some(binding))
                        .map(|binding| (name.clone(), binding)),
                    ScopeItem::Inherit { from_expr, names } => {
                        if let Some(source) = resolve_expr_binding_with(from_expr, &mut lookup) {
                            for name in names {
                                if let Some(binding) = member_binding(&source, name)
                                    && local.get(name) != Some(&binding)
                                {
                                    inherit_updates.push((name.clone(), binding));
                                }
                            }
                        }
                        None
                    },
                }
            };

            for dep in item_deps.drain(..) {
                if registered_deps[idx].insert(dep.clone()) {
                    dependents.entry(dep).or_default().push(idx);
                }
            }

            let mut apply_update = |name: String, binding: Binding| {
                if let Some(deps) = dependents.get(&name) {
                    for &dep_idx in deps {
                        // A dependent strictly later in `current_dirty` will
                        // observe this update within the same pass.
                        if dep_idx > idx && in_current_dirty[dep_idx] {
                            continue;
                        }
                        if !next_dirty_flags[dep_idx] {
                            next_dirty_flags[dep_idx] = true;
                            next_dirty.push(dep_idx);
                        }
                    }
                }
                local.insert(name, binding);
            };

            if let Some((name, binding)) = value_update {
                apply_update(name, binding);
            }
            for (name, binding) in inherit_updates.drain(..) {
                apply_update(name, binding);
            }
        }

        for &idx in &current_dirty {
            in_current_dirty[idx] = false;
        }
        current_dirty.clear();
        if next_dirty.is_empty() {
            break;
        }
        next_dirty.sort_unstable();
        for &idx in &next_dirty {
            next_dirty_flags[idx] = false;
            in_current_dirty[idx] = true;
        }
        std::mem::swap(&mut current_dirty, &mut next_dirty);
    }

    local
}

/// Whether `expr` can be modeled as a binding without materializing nested
/// attrset structures unnecessarily during AST walking.
fn can_resolve_binding(expr: &ast::Expr, env: &Env) -> bool {
    matches!(expr, ast::Expr::AttrSet(_) | ast::Expr::Lambda(_))
        || resolve_expr_binding(expr, env).is_some()
}

/// Resolve a binding's right-hand side to what the bound name will mean.
fn resolve_binding_with(expr: &ast::Expr, env: &mut dyn EnvLookup) -> Option<Binding> {
    match expr {
        ast::Expr::AttrSet(attrset) => Some(attr_set_binding(attrset, env)),
        ast::Expr::Lambda(lambda) => Some(Binding::Lambda(lambda_param_names(lambda))),
        _ => resolve_expr_binding_with(expr, env),
    }
}

/// The names a lambda's parameter binds (a plain parameter or the entries of
/// a pattern).
fn lambda_param_names(lambda: &ast::Lambda) -> HashSet<String> {
    let mut names = HashSet::new();
    match lambda.param() {
        Some(ast::Param::IdentParam(param)) => {
            names.extend(param.ident().as_ref().and_then(ident_name));
        },
        Some(ast::Param::Pattern(pat)) => {
            for entry in pat.pat_entries() {
                names.extend(entry.ident().as_ref().and_then(ident_name));
            }
        },
        None => {},
    }
    names
}

/// Model an attrset literal as a [Binding::Set] of its statically-known
/// members. A `rec { }` literal resolves its members in its own scope.
fn attr_set_binding(attrset: &ast::AttrSet, env: &mut dyn EnvLookup) -> Binding {
    if attrset.rec_token().is_some() {
        let mut members = resolve_recursive_scope(attrset, env);
        members.retain(|_, binding| !matches!(binding, Binding::Opaque));
        return Binding::Set(Rc::new(members));
    }

    let mut members: HashMap<String, Binding> = HashMap::new();
    for entry in attrset.attrpath_values() {
        let Some(attrpath) = entry.attrpath() else {
            continue;
        };
        let mut attrs = attrpath.attrs();
        let Some(first_attr) = attrs.next() else {
            continue;
        };
        if attrs.next().is_some() {
            continue;
        }
        let Some(name) = attr_static_name(&first_attr) else {
            continue;
        };
        let Some(value) = entry.value() else { continue };
        if let Some(binding) = resolve_binding_with(&value, env) {
            members.insert(name, binding);
        }
    }
    for inherit in attrset.inherits() {
        match inherit.from().and_then(|from| from.expr()) {
            Some(from_expr) => {
                if let Some(source) = resolve_expr_binding_with(&from_expr, env) {
                    for attr in inherit.attrs() {
                        if let Some(name) = attr_static_name(&attr)
                            && let Some(binding) = member_binding(&source, &name)
                        {
                            members.insert(name, binding);
                        }
                    }
                }
            },
            None => {
                for attr in inherit.attrs() {
                    if let Some(name) = attr_static_name(&attr)
                        && let Some(binding) = env.lookup(&name)
                    {
                        members.insert(name, binding);
                    }
                }
            },
        }
    }
    Binding::Set(Rc::new(members))
}

/// Resolve an expression to its binding, following the environment for idents
/// and stepping through attrset members for selects. `None` when the
/// expression does not reach anything the scanner can model.
fn resolve_expr_binding(expr: &ast::Expr, env: &Env) -> Option<Binding> {
    let mut lookup = env;
    resolve_expr_binding_with(expr, &mut lookup)
}

fn resolve_expr_binding_with(expr: &ast::Expr, env: &mut dyn EnvLookup) -> Option<Binding> {
    match expr {
        ast::Expr::Ident(ident) => match env.lookup(&ident_name(ident)?)? {
            Binding::Opaque => None,
            binding => Some(binding),
        },
        ast::Expr::Select(select) => {
            let mut current = resolve_expr_binding_with(&select.expr()?, env)?;
            for attr in select.attrpath()?.attrs() {
                current = match (current, attr_static_name(&attr)) {
                    (Binding::Path(path), Some(name)) => Binding::Path(path.append_attribute(name)),
                    // A dynamic component collapses the path and consumes
                    // whatever follows.
                    (Binding::Path(path), None) => {
                        return Some(Binding::Path(path.append_wildcard()));
                    },
                    (Binding::Paths(paths), Some(name)) => Binding::Paths(
                        paths
                            .into_iter()
                            .map(|path| path.append_attribute(&name))
                            .collect(),
                    ),
                    (Binding::Paths(paths), None) => {
                        return Some(Binding::Paths(
                            paths.into_iter().map(AttrPath::append_wildcard).collect(),
                        ));
                    },
                    (Binding::Set(members), Some(name)) => members.get(&name)?.clone(),
                    (Binding::Set(_), None) => return None,
                    (Binding::Lambda(_) | Binding::Import(_), _) => return None,
                    (Binding::Opaque, _) => return None,
                };
            }
            match current {
                Binding::Opaque => None,
                binding => Some(binding),
            }
        },
        // An unapplied `import <static-path>` — applying the bound name later
        // follows the import.
        ast::Expr::Apply(apply) => {
            let ast::Expr::Ident(import_fn) = apply.lambda()? else {
                return None;
            };
            if import_fn.ident_token()?.text() != "import" {
                return None;
            }
            static_path_str(&apply.argument()?).map(Binding::Import)
        },
        // A conditional resolves to whichever branches the scanner can model;
        // all of them must be locked.
        ast::Expr::IfElse(if_else) => {
            let mut paths: BTreeSet<AttrPath> = BTreeSet::new();
            for branch in [if_else.body(), if_else.else_body()].into_iter().flatten() {
                match resolve_expr_binding_with(&branch, env) {
                    Some(Binding::Path(path)) => {
                        paths.insert(path);
                    },
                    Some(Binding::Paths(more)) => paths.extend(more),
                    _ => {},
                }
            }
            (!paths.is_empty()).then_some(Binding::Paths(paths))
        },
        ast::Expr::Paren(paren) => resolve_expr_binding_with(&paren.expr()?, env),
        _ => None,
    }
}

/// The attr-paths a binding denotes: one for an alias, several for a
/// conditional alias, none for sets and opaque bindings.
fn paths_of(binding: Binding) -> Option<BTreeSet<AttrPath>> {
    match binding {
        Binding::Path(path) => Some(BTreeSet::from([path])),
        Binding::Paths(paths) => Some(paths),
        _ => None,
    }
}

/// The attr-paths reachable through a binding when its value escapes into
/// code the scanner cannot follow: an alias's own paths, or every path
/// reachable through the members of a modeled set (recursively). Bindings
/// that carry no catalog paths contribute nothing.
fn escaping_paths_of(binding: &Binding) -> BTreeSet<AttrPath> {
    match binding {
        Binding::Path(path) => BTreeSet::from([path.clone()]),
        Binding::Paths(paths) => paths.clone(),
        Binding::Set(members) => members.values().flat_map(escaping_paths_of).collect(),
        _ => BTreeSet::new(),
    }
}

/// Resolve an expression to the set of attr-paths it may denote.
fn resolve_expr_paths(expr: &ast::Expr, env: &Env) -> Option<BTreeSet<AttrPath>> {
    paths_of(resolve_expr_binding(expr, env)?)
}

/// [resolve_expr_paths] for a select node.
fn resolve_select_paths(select: &ast::Select, env: &Env) -> Option<BTreeSet<AttrPath>> {
    paths_of(resolve_expr_binding(
        &ast::Expr::Select(select.clone()),
        env,
    )?)
}

/// Whether a path reaches into a catalog: a root, the catalog, and something
/// within it — where a wildcard stands in for that last part. Anything
/// shallower is not lockable, so the walker widens it (see
/// [Walker::emit_value_paths]) and [CatalogRef] refuses what is left.
///
/// This measures the path as written, so it only answers for the top-level
/// namespace. Callers inside the walker want [Walker::reaches_package], which
/// re-roots first: a file reached through a forward writes its paths in the
/// namespace it was handed, and judging those raw reads a narrowed forward as
/// shallow forever, which is what lets an import cycle recurse without end.
fn reaches_package(path: &AttrPath) -> bool {
    // A wildcard is always last and stands for whatever it replaced, so it
    // counts as the component reaching into the catalog like any other.
    path.len() >= 3
}

/// The binding `inherit (<source>) <name>;` produces for `name`, given the
/// source's binding: one more component on an attr-path, or a member of a
/// modeled set.
fn member_binding(source: &Binding, name: &str) -> Option<Binding> {
    match source {
        Binding::Path(base) => Some(Binding::Path(base.clone().append_attribute(name))),
        Binding::Paths(bases) => Some(Binding::Paths(
            bases
                .iter()
                .cloned()
                .map(|base| base.append_attribute(name))
                .collect(),
        )),
        Binding::Set(members) => members.get(name).cloned(),
        _ => None,
    }
}

/// The inner application of a two-argument call `f a b`, i.e. `f a`.
fn inner_apply(apply: &ast::Apply) -> Option<ast::Apply> {
    match apply.lambda()? {
        ast::Expr::Apply(inner) => Some(inner),
        _ => None,
    }
}

/// Recognize an `import <path> <arg>` application, returning the import path
/// (`None` when it is not statically known) and the argument expression.
fn extract_import(apply: &ast::Apply) -> Option<(Option<String>, ast::Expr)> {
    let inner = inner_apply(apply)?;
    let ast::Expr::Ident(import_fn) = inner.lambda()? else {
        return None;
    };
    if import_fn.ident_token()?.text() != "import" {
        return None;
    }
    let path = static_path_str(&inner.argument()?);
    Some((path, apply.argument()?))
}

/// The file's package function: the top-level lambda, looked for through
/// wrappers (`let … in`, `with …;`, parentheses) that do not change which
/// function the file evaluates to.
fn top_level_lambda(root: &rnix::Root) -> Option<ast::Lambda> {
    let mut expr = root.expr()?;
    loop {
        match expr {
            ast::Expr::Lambda(lambda) => return Some(lambda),
            ast::Expr::LetIn(let_in) => expr = let_in.body()?,
            ast::Expr::With(with_expr) => expr = with_expr.body()?,
            ast::Expr::Paren(paren) => expr = paren.expr()?,
            _ => return None,
        }
    }
}

/// The name of a file's top-level plain lambda parameter (`cats: …`), if any.
///
/// Parses the imported file before the recursion does, so a syntax error there
/// surfaces as such instead of looking like a pattern parameter and widening the
/// whole root to a sentinel.
fn top_ident_param(content: &str, path: &Path) -> Result<Option<String>, ScanError> {
    let root = parse_nix(content, path)?;
    let Some(ast::Expr::Lambda(lambda)) = root.expr() else {
        return Ok(None);
    };
    let Some(ast::Param::IdentParam(param)) = lambda.param() else {
        return Ok(None);
    };
    Ok(param.ident().as_ref().and_then(ident_name))
}

/// Rewrite a child-rooted path back to the parent's namespace using the
/// child-name → parent-root map of the import that forwarded it. Only the root
/// changes, so a path valid in the child stays valid in the parent.
fn rewrite_root(path: &AttrPath, rewrites: &BTreeMap<String, AttrPath>) -> AttrPath {
    match path.root_name().and_then(|root| rewrites.get(root)) {
        Some(parent) => path.replace_root(parent),
        None => path.clone(),
    }
}

/// Extract a statically-known path or string literal as a string, or `None`
/// for dynamic expressions.
fn static_path_str(expr: &ast::Expr) -> Option<String> {
    match expr {
        ast::Expr::PathRel(p) => Some(p.syntax().text().to_string()),
        ast::Expr::PathAbs(p) => Some(p.syntax().text().to_string()),
        ast::Expr::Str(_) => static_str(expr),
        _ => None,
    }
}

/// Byte offset of a syntax node's start, for [`ScanCtx::report`].
fn offset_of(node: &rnix::SyntaxNode) -> usize {
    u32::from(node.text_range().start()) as usize
}

/// Whether an expression is the `getAttr` builtin, named either bare
/// (`getAttr`) or qualified (`builtins.getAttr`).
fn is_get_attr_fn(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Select(sel) => {
            let Some(ast::Expr::Ident(base)) = sel.expr() else {
                return false;
            };
            if base.ident_token().is_none_or(|t| t.text() != "builtins") {
                return false;
            }
            let Some(path) = sel.attrpath() else {
                return false;
            };
            let attrs: Vec<ast::Attr> = path.attrs().collect();
            attrs.len() == 1
                && matches!(&attrs[0], ast::Attr::Ident(id)
                    if id.ident_token().is_some_and(|t| t.text() == "getAttr"))
        },
        ast::Expr::Ident(id) => id.ident_token().is_some_and(|t| t.text() == "getAttr"),
        _ => false,
    }
}

/// Extract the contents of a string literal with no interpolation, or `None`.
fn static_str(expr: &ast::Expr) -> Option<String> {
    let ast::Expr::Str(s) = expr else { return None };
    static_str_content(s)
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;

    fn root_attributes(names: &[&str]) -> HashSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn analyze_file(content: &str, root_attributes: &HashSet<String>) -> FileInfo {
        analyze_file_at(
            content,
            root_attributes,
            None,
            &mut HashMap::new(),
            &CanonicalPath::new_unchecked("test.nix"),
            &identity_origins(root_attributes),
            &[],
        )
        .expect("scan should succeed")
    }

    /// The paths a file resolves to, rendered. Lockability is the graph's
    /// call, so these are what the walk found, not what survives conversion.
    fn refs(content: &str, root_attributes: &HashSet<String>) -> BTreeSet<String> {
        rendered(analyze_file(content, root_attributes).refs)
    }

    fn rendered(refs: BTreeMap<AttrPath, RefSource>) -> BTreeSet<String> {
        refs.into_keys().map(|path| path.to_string()).collect()
    }

    fn scan_err(content: &str, root_attributes: &HashSet<String>) -> ScanError {
        analyze_file_at(
            content,
            root_attributes,
            None,
            &mut HashMap::new(),
            &CanonicalPath::new_unchecked("test.nix"),
            &identity_origins(root_attributes),
            &[],
        )
        .expect_err("scan should fail")
    }

    fn refs_at(path: &str, root_attributes: &HashSet<String>) -> BTreeSet<String> {
        let path = CanonicalPath::new(path).expect("test fixture missing");
        let content = fs::read_to_string(&path).expect("test fixture missing");
        let dir = path.parent();
        let mut visited = HashMap::new();
        let info = analyze_file_at(
            &content,
            root_attributes,
            dir,
            &mut visited,
            &path,
            &identity_origins(root_attributes),
            &[],
        )
        .expect("scan should succeed");
        rendered(info.refs)
    }

    fn scan_err_at(path: &str, root_attributes: &HashSet<String>) -> ScanError {
        let path = CanonicalPath::new(path).expect("test fixture missing");
        let content = fs::read_to_string(&path).expect("test fixture missing");
        let dir = path.parent();
        let mut visited = HashMap::new();
        analyze_file_at(
            &content,
            root_attributes,
            dir,
            &mut visited,
            &path,
            &identity_origins(root_attributes),
            &[],
        )
        .expect_err("scan should fail")
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn line_col_maps_byte_offsets_to_1_based_positions() {
        // indices: a0 b1 c2 \n3 d4 e5 \n6 f7
        let content = "abc\nde\nf";
        assert_eq!(line_col(content, 0), (1, 1));
        assert_eq!(line_col(content, 2), (1, 3));
        assert_eq!(line_col(content, 4), (2, 1));
        assert_eq!(line_col(content, 7), (3, 1));
    }

    #[test]
    fn no_catalog_refs_fetchpypi() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/no-catalog-refs.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, BTreeSet::new());
    }

    #[test]
    fn no_catalog_refs_rust_package() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/rust-no-catalog.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, BTreeSet::new());
    }

    #[test]
    fn non_catalog_inherit_not_collected() {
        let content = include_str!("../../test_data/catalog_refs/non-catalog-inherit.nix");
        assert_eq!(
            refs(content, &root_attributes(&["catalogs"])),
            BTreeSet::new()
        );
        assert_eq!(
            refs(content, &root_attributes(&["inputs"])),
            BTreeSet::new()
        );
    }

    #[test]
    fn single_inherit_helper() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/single-inherit-helper.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.toolkit.readVersion"]));
    }

    #[test]
    fn two_inherits_toolkit_and_python_pkg() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/two-inherits.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(
            got,
            set(&[
                "catalogs.myorg.toolkit.readVersion",
                "catalogs.myorg.python3Packages.beta-client",
            ])
        );
    }

    #[test]
    fn multi_attr_inherit_expands_all_names() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/multi-attr-inherit.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(
            got,
            set(&[
                "catalogs.myorg.toolkit.readVersion",
                "catalogs.myorg.python3Packages.alpha-lib",
                "catalogs.myorg.python3Packages.delta-util",
                "catalogs.myorg.python3Packages.epsilon-core",
                "catalogs.myorg.python3Packages.eta-parser",
                "catalogs.myorg.python3Packages.theta-worker",
            ])
        );
    }

    #[test]
    fn multi_attr_inherit_no_bare_intermediate_path() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/multi-attr-inherit.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert!(!got.contains("catalogs.myorg.python3Packages"));
        assert!(!got.contains("catalogs.myorg.toolkit"));
    }

    #[test]
    fn direct_select_native_packages() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/direct-select-native.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(
            got,
            set(&[
                "catalogs.myorg.toolkit.readMakeVersion",
                "catalogs.myorg.python3Packages.epsilon-core",
                "catalogs.myorg.proxy-wrap",
                "catalogs.myorg.queue-bin",
            ])
        );
    }

    #[test]
    fn inherit_whole_subattrset() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/inherit-subattrset.nix"),
            &root_attributes(&["catalogs"]),
        );
        // `toolkit` is inherited (an exact depth-2 ref) and then used as an
        // alias in the body (`toolkit.buildGoModule`); the deeper use-site ref
        // canonicalizes to the same package server-side.
        assert_eq!(
            got,
            set(&[
                "catalogs.myorg.toolkit",
                "catalogs.myorg.toolkit.buildGoModule"
            ])
        );
    }

    #[test]
    fn nested_inline_package_does_not_hide_outer_refs() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/nested-inline-package.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(
            got,
            set(&[
                "catalogs.myorg.toolkit.readVersion",
                "catalogs.myorg.python3Packages.alpha-lib",
                "catalogs.myorg.python3Packages.gamma-service",
                "catalogs.myorg.python3Packages.theta-worker",
            ])
        );
    }

    #[test]
    fn passthru_src_access_via_alias() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/passthru-src-access.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(
            got,
            set(&[
                "catalogs.myorg.toolkit.readVersion",
                "catalogs.myorg.python3Packages.gamma-service",
                "catalogs.myorg.python3Packages.zeta-api",
                "catalogs.myorg.queue-bin",
                "catalogs.myorg.queue-bin.src",
            ])
        );
    }

    #[test]
    fn inputs_only_with_input_roots() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/inputs-only.nix"),
            &root_attributes(&["inputs"]),
        );
        // `inputs.self` is used at catalog depth in value positions
        // (`src = inputs.self;`, `"${inputs.self}/VERSION"`), so it widens to
        // a sentinel rather than an unresolvable exact ref.
        assert_eq!(
            got,
            set(&[
                "inputs.nixpkgs.lib",
                "inputs.nixpkgs.lib.fileContents",
                "inputs.devtools-flake.packages.default",
                "inputs.self.*",
            ])
        );
    }

    #[test]
    fn inputs_only_with_catalog_roots_returns_nothing() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/inputs-only.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, BTreeSet::new());
    }

    #[test]
    fn mixed_roots_catalog_only() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/mixed-roots.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(
            got,
            set(&[
                "catalogs.myorg.toolkit.readVersion",
                "catalogs.myorg.python3Packages.alpha-lib",
            ])
        );
    }

    #[test]
    fn mixed_roots_inputs_only() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/mixed-roots.nix"),
            &root_attributes(&["inputs"]),
        );
        assert_eq!(
            got,
            set(&[
                "inputs.nixpkgs.lib",
                "inputs.nixpkgs.lib.fakeStr",
                "inputs.devtools-flake.packages.default",
            ])
        );
    }

    #[test]
    fn mixed_roots_both() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/mixed-roots.nix"),
            &root_attributes(&["catalogs", "inputs"]),
        );
        assert_eq!(
            got,
            set(&[
                "catalogs.myorg.toolkit.readVersion",
                "catalogs.myorg.python3Packages.alpha-lib",
                "inputs.nixpkgs.lib",
                "inputs.nixpkgs.lib.fakeStr",
                "inputs.devtools-flake.packages.default",
            ])
        );
    }

    #[test]
    fn dep_arguments_collected_through_wrapped_lambda() {
        // The dependency arguments come from the eventual package function,
        // regardless of the wrappers around it.
        let cases: &[(&str, &[&[&str]])] = &[
            ("{ catalogs, somedep }: catalogs.myorg.pkg", &[&["somedep"]]),
            (
                "let x = 1; in { catalogs, somedep }: catalogs.myorg.pkg",
                &[&["somedep"]],
            ),
            (
                "with builtins; { catalogs, somedep }: catalogs.myorg.pkg",
                &[&["somedep"]],
            ),
            ("({ catalogs, somedep }: catalogs.myorg.pkg)", &[&[
                "somedep",
            ]]),
        ];
        for (content, expected) in cases {
            let expected: Vec<Vec<String>> = expected
                .iter()
                .map(|dep| dep.iter().map(|s| s.to_string()).collect())
                .collect();
            assert_eq!(
                analyze_file(content, &root_attributes(&["catalogs"])).dependency_args,
                expected,
                "content: {content}"
            );
        }
    }

    #[test]
    fn with_direct_namespace_emits_sentinel() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/with-namespace.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.*"]));
    }

    #[test]
    fn with_namespace_does_not_emit_bare_path() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/with-namespace.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert!(!got.contains("catalogs.myorg"));
    }

    #[test]
    fn with_alias_namespace_emits_sentinel() {
        let got = refs(
            "{ catalogs }: let org = catalogs.myorg; in with org; toolkit",
            &root_attributes(&["catalogs"]),
        );
        assert!(got.contains("catalogs.myorg.*"), "got: {got:?}");
    }

    #[test]
    fn with_non_rooted_namespace_falls_through() {
        let got = refs(
            "{ catalogs }: with { x = 1; }; catalogs.myorg.pkg",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.pkg"]));
    }

    #[test]
    fn with_body_direct_refs_still_collected() {
        let got = refs(
            "{ catalogs }: with catalogs.myorg; catalogs.other.pkg",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.*", "catalogs.other.pkg"]));
    }

    #[test]
    fn aliased_select_single_level() {
        // The alias RHS names a whole catalog, which can never resolve as an
        // exact ref; only the use site drives the ref.
        let got = refs(
            "{ catalogs }: let org = catalogs.myorg; in org.toolkit",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.toolkit"]));
    }

    #[test]
    fn aliased_select_chained() {
        let got = refs(
            include_str!("../../test_data/catalog_refs/aliased-select.nix"),
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(
            got,
            set(&[
                "catalogs.myorg.toolkit",
                "catalogs.myorg.toolkit.readVersion",
            ])
        );
    }

    #[test]
    fn aliased_select_order_independent() {
        let got = refs(
            "{ catalogs }: let b = a.hello; a = catalogs.myorg; in b",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.hello"]));
    }

    #[test]
    fn alias_rebound_as_lambda_param_not_emitted() {
        // `org` inside `g` is the lambda's own parameter, not the outer alias,
        // and the outer alias is never used in a value position.
        let got = refs(
            "{ catalogs, x }: let org = catalogs.myorg; g = org: org.other; in g x",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, BTreeSet::new());
    }

    #[test]
    fn rec_attrset_members_alias_each_other() {
        // `rec { }` scopes like `let`: `org` is visible to `pkg`. The set is
        // the file's value, so the catalog-level member also escapes.
        let got = refs(
            "{ catalogs }: rec { org = catalogs.myorg; pkg = org.toolkit; }",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.*", "catalogs.myorg.toolkit"]));
    }

    #[test]
    fn recursive_scope_resolves_forward_references() {
        let cases: &[(&str, &[&str])] = &[
            // A conditional branch referencing a later binding still unions
            // that branch.
            (
                "{ catalogs, x }: let org = if x then catalogs.a else other; other = catalogs.b; in org.pkg",
                &["catalogs.a.pkg", "catalogs.b.pkg"],
            ),
            // A set member referencing a later binding resolves through it.
            (
                "{ catalogs }: let s = { helper = other; }; other = catalogs.othercat; in s.helper.pkg",
                &["catalogs.othercat.pkg"],
            ),
            // An inherit whose source is a modeled set binds the member as an
            // alias; the use site drives the ref.
            (
                "{ catalogs }: let s = { org = catalogs.myorg; }; inherit (s) org; in org.pkg",
                &["catalogs.myorg.pkg"],
            ),
            // The same stepping works for a set literal's own inherits.
            (
                "{ catalogs }: let s = { org = catalogs.myorg; }; t = { inherit (s) org; }; in t.org.pkg",
                &["catalogs.myorg.pkg"],
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
    }

    #[test]
    fn self_referential_alias_terminates() {
        // `a` can only evaluate through the else branch (forcing the then
        // branch recurses forever in Nix too). The property under test is
        // that resolution terminates with the base ref locked; the exact
        // tail refs past it depend on the resolution pass cap.
        let got = refs(
            "{ catalogs, x }: let a = if x then a.sub else catalogs.b.pkg; in a",
            &root_attributes(&["catalogs"]),
        );
        assert!(got.contains("catalogs.b.pkg"), "got: {got:?}");
    }

    #[test]
    fn attrset_member_alias_resolves_through_select() {
        let got = refs(
            "{ catalogs }: let s = { org = catalogs.myorg; }; in s.org.toolkit",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.toolkit"]));
    }

    #[test]
    fn conditional_alias_unions_resolvable_branches() {
        let cases: &[(&str, &[&str])] = &[
            // The alias may be either catalog at runtime; lock both.
            (
                "{ catalogs, x }: let org = if x then catalogs.a else catalogs.b; in org.pkg",
                &["catalogs.a.pkg", "catalogs.b.pkg"],
            ),
            // A branch the scanner cannot model contributes nothing.
            (
                "{ catalogs, x, y }: let org = if x then catalogs.a else y; in org.pkg",
                &["catalogs.a.pkg"],
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
    }

    #[test]
    fn escaping_catalogs_emit_sentinels() {
        let cases: &[(&str, &[&str])] = &[
            // A whole catalog escapes through an alias.
            ("{ catalogs, f }: let org = catalogs.myorg; in f org", &[
                "catalogs.myorg.*",
            ]),
            // A modeled set escapes through every path reachable from its
            // members.
            (
                "{ catalogs, f }: let s = { org = catalogs.myorg; }; in f s",
                &["catalogs.myorg.*"],
            ),
            (
                "{ catalogs, f }: let s = { org = catalogs.myorg; }; in f { inherit s; }",
                &["catalogs.myorg.*"],
            ),
            // A `rec { }` literal in value position escapes like a plain set;
            // its members still resolve against each other.
            ("{ catalogs, f }: f rec { org = catalogs.myorg; }", &[
                "catalogs.myorg.*",
            ]),
            (
                "{ catalogs, f }: f rec { org = catalogs.myorg; pkg = org.tool; }",
                &["catalogs.myorg.*", "catalogs.myorg.tool"],
            ),
            ("{ catalogs }: rec { org = catalogs.myorg; }", &[
                "catalogs.myorg.*",
            ]),
            // A select reaching a nested modeled set escapes its members.
            (
                "{ catalogs, f }: let t = { sub = { org = catalogs.myorg; }; }; in f t.sub",
                &["catalogs.myorg.*"],
            ),
            // `with` over a modeled set: the body's names are not statically
            // bound, but the escaping members cover them.
            (
                "{ catalogs }: let s = { org = catalogs.myorg; }; in with s; org.pkg",
                &["catalogs.myorg.*"],
            ),
            // A dynamic member of a modeled set may be any member.
            (
                "{ catalogs, x }: let s = { org = catalogs.myorg; }; in s.${x}.pkg",
                &["catalogs.myorg.*"],
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
    }

    #[test]
    fn escaping_root_namespace_widens_to_the_root() {
        // The walk records the widening; that a root wildcard cannot be locked
        // is the graph's call, once forwarding has settled every path (see
        // `root_wildcard_fails_the_scan`).
        let cases = [
            // The root escapes into an opaque function.
            "{ catalogs, f }: f catalogs",
            // Escape positions other than function arguments.
            "{ catalogs }: [ catalogs ]",
            "{ catalogs, f }: f { inherit catalogs; }",
            // Helper-lambda indirection: the lambda parameter is opaque, so
            // the refs inside it are invisible and the root escapes whole.
            "{ catalogs }: let f = c: c.myorg.toolkit; in f catalogs",
            // The @-name carries the root, so passing it whole escapes the
            // root like `f catalogs` does.
            "args@{ catalogs, f, ... }: f args",
        ];
        for content in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(&["catalogs.*"]),
                "content: {content}"
            );
        }
    }

    #[test]
    fn unresolved_member_select_on_modeled_set_is_consumed() {
        let cases: &[(&str, &[&str])] = &[
            // Selecting an unknown member cannot leak the other members.
            (
                "{ catalogs }: let s = { org = catalogs.myorg; }; in s.unknown",
                &[],
            ),
            // The common `args.pname`-style access with an @-pattern.
            ("args@{ catalogs, ... }: args.pname", &[]),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
    }

    #[test]
    fn at_pattern_passed_to_known_lambda_escapes_only_uncovered_roots() {
        let cases: &[(&str, &[&str])] = &[
            // The lambda binds the root under the same name, so the body was
            // walked with it and the whole-set argument is consumed.
            (
                "args@{ catalogs, ... }: let mkPkg = { catalogs }: catalogs.myorg.inner; in mkPkg args",
                &["catalogs.myorg.inner"],
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
        // A lambda that binds the namespace under a different name cannot be
        // matched to the set's root member (and its body is walked with an
        // opaque parameter), so the root escapes.
        let got = refs(
            "args@{ catalogs, ... }: let mkPkg = { cats }: cats.myorg.inner; in mkPkg args",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.*"]));
    }

    #[test]
    fn known_lambda_inherit_from_wrapper_is_consumed() {
        // `inherit (wrapper) catalogs;` binds the root under the lambda's own
        // `catalogs` parameter, so the body was walked with it: the argument
        // is consumed, not an escape.
        let got = refs(
            "{ catalogs }: let wrapper = { inherit catalogs; }; mkPkg = { catalogs }: catalogs.myorg.viaWrapper; in mkPkg { inherit (wrapper) catalogs; }",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.viaWrapper"]));
    }

    #[test]
    fn catalog_level_value_use_emits_sentinel() {
        // Passing a whole catalog to a function makes every member reachable;
        // an exact `catalogs.myorg` ref would be unresolvable.
        let got = refs(
            "{ catalogs }: builtins.attrValues catalogs.myorg",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.*"]));
    }

    #[test]
    fn select_or_default_scans_both_arms() {
        let got = refs(
            "{ catalogs }: catalogs.a.b or catalogs.c.d",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.a.b", "catalogs.c.d"]));
    }

    #[test]
    fn get_attr_key_subexpression_scanned() {
        let got = refs(
            "{ catalogs, f }: builtins.getAttr (f catalogs.a.key) catalogs.myorg",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.a.key", "catalogs.myorg.*"]));
    }

    #[test]
    fn dynamic_attr_interpolation_scanned() {
        let got = refs(
            "{ catalogs }: catalogs.myorg.${catalogs.a.name}",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.a.name", "catalogs.myorg.*"]));
    }

    #[test]
    fn ident_aliases_resolve_through_scope() {
        let cases: &[(&str, &[&str])] = &[
            // A whole-root alias: uses through it are ordinary refs.
            ("{ catalogs }: let c = catalogs; in c.myorg.pkg", &[
                "catalogs.myorg.pkg",
            ]),
            // An alias of an alias resolves transitively.
            ("{ catalogs }: let c = catalogs; d = c; in d.myorg.pkg", &[
                "catalogs.myorg.pkg",
            ]),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
    }

    #[test]
    fn inherit_from_root_and_alias_ident() {
        let cases: &[(&str, &[&str])] = &[
            // Inheriting a member of the bare root names a whole catalog,
            // which can never resolve as an exact ref — widen to a sentinel.
            ("{ catalogs }: { inherit (catalogs) myorg; }", &[
                "catalogs.myorg.*",
            ]),
            // The inherit source may be an alias ident, not just a select.
            (
                "{ catalogs }: let org = catalogs.myorg; in { inherit (org) toolkit; }",
                &["catalogs.myorg.toolkit"],
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
    }

    #[test]
    fn binding_inherit_of_catalog_member_acts_as_alias() {
        let cases: &[(&str, &[&str])] = &[
            // A catalog-level member inherited in a binding scope only
            // defines an alias, like `let myorg = catalogs.myorg;` — the
            // alias's use sites drive the refs.
            (
                "{ catalogs }: let inherit (catalogs) myorg; in myorg.pkg",
                &["catalogs.myorg.pkg"],
            ),
            // An unused inherit binding is never evaluated and locks
            // nothing, like an unused alias binding.
            ("{ catalogs }: let inherit (catalogs) myorg; in null", &[]),
            // A quoted name is a component like any other; whether the
            // catalog holds one is not the scanner's call.
            (
                "{ catalogs }: let inherit (catalogs.myorg) \"a.b\"; in null",
                &["catalogs.myorg.\"a.b\""],
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
    }

    #[test]
    fn inherit_bound_name_acts_as_alias() {
        let got = refs(
            "{ catalogs }: let inherit (catalogs.myorg) toolkit; in toolkit.readVersion",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(
            got,
            set(&[
                "catalogs.myorg.toolkit",
                "catalogs.myorg.toolkit.readVersion"
            ])
        );
    }

    #[test]
    fn shadowed_root_names_do_not_emit() {
        // A let binding shadows a root for its whole scope.
        let got = refs(
            "{ catalogs }: let catalogs = { other.pkg = null; }; in catalogs.other.pkg",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, BTreeSet::new());
    }

    #[test]
    fn root_named_lambda_params_stay_rooted() {
        let cases: &[(&str, &[&str])] = &[
            // A helper lambda taking the namespace under the root's name and
            // applied to it: its body refs are real and must be locked.
            (
                "{ catalogs }: let mkPkg = { catalogs }: catalogs.myorg.helper-used; in mkPkg { inherit catalogs; }",
                &["catalogs.myorg.helper-used"],
            ),
            // A `rec { }` argument classifies its entries like a plain set:
            // the forwarded root is consumed, not an escape.
            (
                "{ catalogs }: let mkPkg = { catalogs }: catalogs.myorg.helper-used; in mkPkg rec { inherit catalogs; version = \"1\"; }",
                &["catalogs.myorg.helper-used"],
            ),
            // Even when the application passes something else, assuming the
            // parameter is the namespace can only add refs that fail loudly;
            // assuming the opposite would under-lock silently.
            (
                "{ catalogs }: let f = catalogs: catalogs.other.pkg; in f {}",
                &["catalogs.other.pkg"],
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
    }

    #[test]
    fn at_pattern_bind_carries_the_pattern_entries() {
        let cases: &[(&str, &[&str])] = &[
            // The @-name is the whole argument set; the root member keeps its
            // root meaning through it.
            ("args@{ catalogs, ... }: args.catalogs.myorg.pkg", &[
                "catalogs.myorg.pkg",
            ]),
            // The bind may appear on either side of the pattern.
            ("{ catalogs, ... }@args: args.catalogs.myorg.pkg", &[
                "catalogs.myorg.pkg",
            ]),
            // A non-root member stays opaque.
            ("args@{ catalogs, pkgs, ... }: args.pkgs.foo", &[]),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
    }

    #[test]
    fn conditional_branch_refs_both_collected() {
        let got = refs(
            "{ catalogs, x }: if x then catalogs.a.p else catalogs.b.q",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.a.p", "catalogs.b.q"]));
    }

    #[test]
    fn nested_lambda_body_refs_collected() {
        let got = refs(
            "{ catalogs }: x: catalogs.myorg.pkg",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.pkg"]));
    }

    #[test]
    fn consumed_source_dynamic_components_scanned() {
        let cases: &[(&str, &[&str])] = &[
            // The inherit source is consumed, but the dynamic component
            // inside it holds a ref of its own.
            (
                "{ catalogs }: { inherit (catalogs.myorg.${catalogs.a.name}) x; }",
                &["catalogs.a.name", "catalogs.myorg.*"],
            ),
            (
                "{ catalogs }: builtins.getAttr \"k\" catalogs.myorg.${catalogs.a.name}",
                &["catalogs.a.name", "catalogs.myorg.*"],
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
        // The `with` namespace is dynamic at the catalog component, so it
        // widens to the root even though the dynamic component holds a
        // resolvable ref of its own.
        let got = refs(
            "{ catalogs }: with catalogs.${catalogs.a.name}; toolkit",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.*", "catalogs.a.name"]));
    }

    #[test]
    fn quoted_attrs_static_when_valid_names() {
        let cases: &[(&str, &[&str])] = &[
            // A non-interpolated string attr is an ordinary static component,
            // rendered bare when Nix would read it as an identifier.
            (r#"{ catalogs }: catalogs.myorg."with-dash".x"#, &[
                "catalogs.myorg.with-dash.x",
            ]),
            // A quoted attr containing `.` is one component, not two: it is
            // recorded as written and rendered back quoted.
            (r#"{ catalogs }: catalogs.myorg."foo.bar""#, &[
                r#"catalogs.myorg."foo.bar""#,
            ]),
            // Quoted inherit names are components too, not silently dropped.
            (
                r#"{ catalogs }: { inherit (catalogs.myorg) "with-dash" baz; }"#,
                &["catalogs.myorg.baz", "catalogs.myorg.with-dash"],
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
    }

    #[test]
    fn dynamic_attr_emits_sentinel() {
        let got = refs(
            "{ catalogs, name }: catalogs.myorg.${name}",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.*"]));
    }

    #[test]
    fn dynamic_attr_at_first_component_escapes_the_root() {
        // A dynamic catalog name could be any catalog, so the path widens to
        // the root.
        let got = refs(
            "{ catalogs, org }: catalogs.${org}.pkg",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.*"]));
    }

    #[test]
    fn dynamic_attr_stops_at_first_dynamic_component() {
        let got = refs(
            "{ catalogs, name }: catalogs.myorg.${name}.subpkg",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.*"]));
    }

    #[test]
    fn dynamic_attr_at_set_depth_emits_set_sentinel() {
        // The sentinel keeps the full static prefix: a dynamic member of a
        // package set widens to the set (`<catalog>.<set>.*`), not the whole
        // catalog.
        let got = refs(
            "{ catalogs, name }: catalogs.myorg.pythonPackages.${name}",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.pythonPackages.*"]));
    }

    #[test]
    fn get_attr_static_key_qualified() {
        let got = refs(
            "{ catalogs }: builtins.getAttr \"hello\" catalogs.myorg",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.hello"]));
    }

    #[test]
    fn get_attr_static_key_bare() {
        let got = refs(
            "{ catalogs }: with builtins; getAttr \"hello\" catalogs.myorg",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.hello"]));
    }

    #[test]
    fn get_attr_dynamic_key_emits_sentinel() {
        let got = refs(
            "{ catalogs, name }: builtins.getAttr name catalogs.myorg",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.*"]));
    }

    #[test]
    fn get_attr_with_alias_target() {
        let got = refs(
            "{ catalogs, name }: let org = catalogs.myorg; in builtins.getAttr \"hello\" org",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.hello"]));
    }

    #[test]
    fn get_attr_non_rooted_target_ignored() {
        let got = refs(
            "{ catalogs, someOtherAttrset }: builtins.getAttr \"hello\" someOtherAttrset",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, BTreeSet::new());
    }

    #[test]
    fn import_inherit_catalogs_follows_into_helper() {
        let got = refs_at(
            "test_data/catalog_refs/import-entry.nix",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.toolkit.readVersion"]));
    }

    #[test]
    fn import_explicit_catalogs_arg_followed() {
        let got = refs_at(
            "test_data/catalog_refs/import-entry-explicit.nix",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.toolkit.readVersion"]));
    }

    #[test]
    fn import_without_catalogs_not_followed() {
        let got = refs(
            "{ catalogs }: let x = import ./import-helper.nix { foo = 1; }; in catalogs.myorg.pkg",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.pkg"]));
    }

    #[test]
    fn import_renamed_root_followed_and_rewritten() {
        let got = refs_at(
            "test_data/catalog_refs/import-entry-renamed.nix",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.toolkit.readVersion"]));
    }

    #[test]
    fn import_arg_namespace_not_forwarded_escapes() {
        let cases: &[(&str, &[&str])] = &[
            // A catalog-level alias as an import argument is not forwarded
            // A modeled set argument is not a path, so it is not forwarded and
            // escapes through its members.
            (
                "{ catalogs }: let s = { org = catalogs.myorg; }; in import ./x.nix { arg = s; }",
                &["catalogs.myorg.*"],
            ),
            // A package-deep value is an exact ref, not an escape.
            (
                "{ catalogs }: import ./x.nix { dep = catalogs.myorg.pkg; }",
                &["catalogs.myorg.pkg"],
            ),
            (
                "{ catalogs }: let pkg = catalogs.myorg.pkg; in import ./x.nix { inherit pkg; }",
                &["catalogs.myorg.pkg"],
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
    }

    #[test]
    fn import_arg_forwarded_namespaces_are_consumed() {
        let cases: &[(&str, &[&str])] = &[
            ("{ catalogs }: import ./x.nix { inherit catalogs; }", &[]),
            ("{ catalogs }: import ./x.nix { cats = catalogs; }", &[]),
            // Forwarding a root that lives in a member of a modeled set.
            (
                "{ catalogs }: let wrapper = { inherit catalogs; }; in import ./x.nix { inherit (wrapper) catalogs; }",
                &[],
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
    }

    #[test]
    fn import_whole_root_argument_followed() {
        let got = refs_at(
            "test_data/catalog_refs/import-entry-whole.nix",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.whole-pkg"]));
    }

    #[test]
    fn import_narrowed_namespace_is_followed_and_rewritten() {
        // A catalog forwarded into a helper is scanned through, and the
        // helper's paths come back under it. `myorg.pkg` is one component in
        // the helper but package-deep once rewritten, which is why depth is
        // judged after rewriting rather than per file.
        let got = refs_at(
            "test_data/catalog_refs/narrowed-forward/entry.nix",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(
            got,
            set(&["catalogs.myorg.pkg", "catalogs.myorg.toolkit.readVersion",])
        );
    }

    #[test]
    fn import_whole_root_to_pattern_param_escapes() {
        // The helper destructures the namespace with a pattern parameter; its
        // entries are namespace members, not root_attributes, so they cannot
        // be bound statically. The whole namespace escapes rather than being
        // dropped.
        let got = refs_at(
            "test_data/catalog_refs/import-entry-pattern.nix",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.*"]));
    }

    #[test]
    fn import_root_name_bound_to_other_value_not_followed() {
        let got = refs_at(
            "test_data/catalog_refs/import-entry-shadowed.nix",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.direct-pkg"]));
    }

    #[test]
    fn import_directory_target_resolves_default_nix() {
        let got = refs_at(
            "test_data/catalog_refs/import-entry-dir.nix",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.dir-pkg"]));
    }

    #[test]
    fn import_dynamic_path_forwarding_root_widens() {
        // The import target is not statically known, so the forwarded
        // namespace escapes analysis and widens (a warning names the dynamic
        // path).
        let got = refs(
            "{ catalogs, p }: import p { inherit catalogs; }",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.*"]));
    }

    #[test]
    fn import_same_file_under_different_forwards_scans_both() {
        let got = refs_at(
            "test_data/catalog_refs/diamond-import/entry.nix",
            &root_attributes(&["catalogs", "inputs"]),
        );
        assert_eq!(
            got,
            set(&["catalogs.somepkg.someattr", "inputs.somepkg.someattr"])
        );
    }

    #[test]
    fn import_same_file_under_composed_forwards_scans_both() {
        // The two chains reach common.nix with textually identical immediate
        // forwardings (`{ ns = cats; }`) that compose to different top-level
        // root_attributes; both compositions must be scanned.
        let got = refs_at(
            "test_data/catalog_refs/deep-diamond/entry.nix",
            &root_attributes(&["catalogs", "inputs"]),
        );
        assert_eq!(
            got,
            set(&["catalogs.somepkg.someattr", "inputs.somepkg.someattr"])
        );
    }

    #[test]
    fn import_cycle_terminates_and_collects_refs() {
        let got = refs_at(
            "test_data/catalog_refs/import-cycle/entry.nix",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(
            got,
            set(&["catalogs.myorg.cycle-pkg", "catalogs.myorg.entry-pkg"])
        );
    }

    #[test]
    fn package_deep_forward_is_not_followed() {
        // The argument is two components in the file that writes it, so judged
        // as written it looks like a namespace to forward. Re-rooted it is
        // already a package, and a package passed into an import is a value,
        // not a namespace the imported file writes paths under.
        let got = refs_at(
            "test_data/catalog_refs/narrowed-forward-deep/entry.nix",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.pkg"]));
    }

    #[test]
    fn narrowed_forward_cycle_terminates() {
        // A cycle whose forward narrows on every lap: the local path stays the
        // same length while the namespace it lands in grows, so the drain's
        // visited key never repeats. Only re-rooting before judging depth ends
        // it.
        let got = refs_at(
            "test_data/catalog_refs/narrowed-forward-cycle/entry.nix",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.pkg"]));
    }

    #[test]
    fn import_unreadable_target_fails_scan() {
        // The import target cannot be read, so the refs it would contribute
        // through the forwarded namespaces cannot be discovered; the scan
        // fails rather than silently under-locking — for both forwarding
        // shapes.
        let cases = [
            (
                "test_data/catalog_refs/import-entry-unreadable.nix",
                (3, 15),
            ),
            (
                "test_data/catalog_refs/import-entry-unreadable-whole.nix",
                (4, 15),
            ),
        ];
        // The scan names files canonically. The missing target has no
        // canonical form of its own, so it is named under the canonical
        // directory the import resolved against.
        let dir = fs::canonicalize("test_data/catalog_refs").unwrap();
        for (path, position) in cases {
            let err = scan_err_at(path, &root_attributes(&["catalogs"]));
            assert_matches!(
                err,
                ScanError::UnreadableFile {
                    file,
                    source,
                    imported_from: Some(site),
                } if file == dir.join("no-such-helper.nix")
                    && source.kind() == std::io::ErrorKind::NotFound
                    && site == ImportSite {
                        file: fs::canonicalize(path).unwrap(),
                        position,
                    },
                "fixture: {path}"
            );
        }
    }

    #[test]
    fn unparsable_file_fails_scan() {
        // rnix recovers from the malformed binding and yields a partial tree,
        // which would drop the refs in the broken region; the scan fails
        // instead, pointing at the syntax error.
        let path = "test_data/catalog_refs/invalid-syntax.nix";
        let err = scan_err_at(path, &root_attributes(&["catalogs"]));
        // Asserted through the rendered message: it names the file and the
        // position, and the parse error's exact shape is rnix's to change.
        // The scan names files canonically; `scan_package` is what re-expresses
        // them against the package-set root.
        let canonical = fs::canonicalize(path).unwrap();
        assert_eq!(
            err.to_string(),
            format!("Invalid Nix syntax at {}:5:11", canonical.display())
        );
    }

    #[test]
    fn unparsable_import_target_fails_scan_naming_the_import() {
        // A syntax error in an imported file is reported against that file,
        // not the entry that forwards into it. The two forwarding shapes are
        // detected in different places: the attrset form parses the target in
        // the recursion, the whole-root form earlier, in `top_ident_param`.
        // Without the latter's check the unparsed target reads as a pattern
        // parameter and widens the root to `catalogs.*` instead of failing.
        let target =
            fs::canonicalize("test_data/catalog_refs/parse-error-import/broken.nix").unwrap();
        let cases = [
            "test_data/catalog_refs/parse-error-import/entry.nix",
            "test_data/catalog_refs/parse-error-import/whole-root.nix",
        ];
        for path in cases {
            let err = scan_err_at(path, &root_attributes(&["catalogs"]));
            assert_eq!(
                err.to_string(),
                format!("Invalid Nix syntax at {}:4:12", target.display()),
                "fixture: {path}"
            );
        }
    }

    #[test]
    fn import_let_bound_function_followed() {
        let got = refs_at(
            "test_data/catalog_refs/import-entry-letbound.nix",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(got, set(&["catalogs.myorg.toolkit.readVersion"]));
    }

    #[test]
    fn import_direct_refs_in_entry_still_collected() {
        let got = refs_at(
            "test_data/catalog_refs/import-entry-with-direct-ref.nix",
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(
            got,
            set(&[
                "catalogs.myorg.extra-pkg",
                "catalogs.myorg.toolkit.readVersion",
            ])
        );
    }

    #[test]
    fn undeclared_root_reference_is_an_error() {
        // Each case references `catalogs` through a different emit path while
        // the top-level lambda does not declare it; the expected position is
        // the first use.
        let cases = [
            (
                "direct select",
                "{ mkDerivation }:\nmkDerivation {\n  version = catalogs.myorg.toolkit.readVersion;\n}\n",
                (3, 13),
            ),
            (
                "namespace escaping as a value",
                "{ mkDerivation }:\nmkDerivation {\n  passthru = catalogs;\n}\n",
                (3, 14),
            ),
            (
                "inherit from the namespace",
                "{ mkDerivation }:\nlet\n  inherit (catalogs.myorg.toolkit) readVersion;\nin\nmkDerivation { version = readVersion; }\n",
                (3, 36),
            ),
            (
                "with over the namespace",
                "{ mkDerivation }:\nwith catalogs;\nmkDerivation { }\n",
                (2, 1),
            ),
        ];
        for (label, content, position) in cases {
            let err = scan_err(content, &root_attributes(&["catalogs"]));
            assert_matches!(
                err,
                ScanError::UndeclaredRoot {
                    root,
                    file,
                    position: got,
                } if root == "catalogs"
                    && file == Path::new("test.nix")
                    && got == Some(position),
                "{label}",
            );
        }
    }

    #[test]
    fn root_named_inner_param_only_rooted_when_file_can_receive_root() {
        let cases: &[(&str, &[&str])] = &[
            // The file's top level cannot receive `catalogs`, so an inner
            // parameter of that name cannot be the namespace; its uses are
            // not refs and must not trip the undeclared-root rejection.
            (
                "{ mkDerivation }: let f = catalogs: catalogs.version; in mkDerivation { v = f { version = \"1\"; }; }",
                &[],
            ),
            // An unrecognized top-level shape fails open: the parameter
            // keeps its root meaning.
            ("let f = catalogs: catalogs.other.pkg; in f {}", &[
                "catalogs.other.pkg",
            ]),
        ];
        for (content, expected) in cases {
            assert_eq!(
                refs(content, &root_attributes(&["catalogs"])),
                set(expected),
                "content: {content}"
            );
        }
    }

    #[test]
    fn undeclared_root_without_references_is_not_an_error() {
        let content = "{ mkDerivation }: mkDerivation { pname = \"tool\"; }";
        assert_eq!(
            refs(content, &root_attributes(&["catalogs"])),
            BTreeSet::new()
        );
    }

    #[test]
    fn let_bound_root_name_shadows_without_error() {
        let content = "{ config }:\nlet catalogs = config;\nin catalogs.myorg.toolkit.readVersion";
        assert_eq!(
            refs(content, &root_attributes(&["catalogs"])),
            BTreeSet::new()
        );
    }

    #[test]
    fn unrecognized_top_level_shape_scans_leniently() {
        // A let-wrapped file still evaluates to a function, but the scanner
        // cannot see its parameters; the declaration check fails open and the
        // refs are kept.
        let content = "let version = \"1.0\";\nin { mkDerivation }:\nmkDerivation { v = catalogs.myorg.pkg.readVersion; }";
        assert_eq!(
            refs(content, &root_attributes(&["catalogs"])),
            set(&["catalogs.myorg.pkg.readVersion"])
        );
    }

    #[test]
    fn undeclared_root_forwarded_to_import_errors_at_forward_site() {
        let path = CanonicalPath::new("test_data/catalog_refs/undeclared-forward/entry.nix")
            .expect("test fixture missing");
        let content = fs::read_to_string(&path).expect("test fixture missing");
        let err = analyze_file_at(
            &content,
            &root_attributes(&["catalogs"]),
            path.parent(),
            &mut HashMap::new(),
            &path,
            &identity_origins(&root_attributes(&["catalogs"])),
            &[],
        )
        .expect_err("scan should fail");
        assert_matches!(
            err,
            ScanError::UndeclaredRoot {
                root,
                file,
                position,
            } if root == "catalogs" && file == *path && position == Some((6, 35))
        );
    }

    #[test]
    fn nested_scope_shadowing_preserves_outer_bindings() {
        let got = refs(
            indoc::indoc! {r#"
                { catalogs }:
                let
                  x = catalogs.myorg;
                  nonrec = { x = 1; y = x; };
                  recset = rec { x = 1; y = x; };
                in
                [
                  nonrec.y.pkgA
                  recset.y.pkgB
                  (let inherit x; y = x; in y.pkgC)
                  (let x = 2; in x.pkgD)
                  x.pkgE
                ]
            "#},
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(
            got,
            set(&[
                "catalogs.myorg.pkgA",
                "catalogs.myorg.pkgC",
                "catalogs.myorg.pkgE",
            ])
        );
    }

    #[test]
    fn recursive_scope_resolves_multi_hop_and_nested_rec_dependencies() {
        let got = refs(
            indoc::indoc! {r#"
                { catalogs, cond }:
                let
                  a = b.l1;
                  b = c.l2;
                  c = nested.inner;
                  nested = rec {
                    inner = hop;
                    hop = late;
                  };
                  inherit (nested) inner;
                  branch = if cond then inner else late2;
                  late = catalogs.myorg;
                  late2 = catalogs.other;
                in
                [ a.pkg1 branch.pkg2 ]
            "#},
            &root_attributes(&["catalogs"]),
        );
        assert_eq!(
            got,
            set(&[
                "catalogs.myorg.l2",
                "catalogs.myorg.l2.l1",
                "catalogs.myorg.l2.l1.pkg1",
                "catalogs.myorg.pkg2",
                "catalogs.other.pkg2",
            ])
        );
    }

    #[test]
    fn large_rec_and_nested_attrset_scope_resolves_accurately() {
        use std::fmt::Write as _;

        let mut nix = String::from("{ catalogs }:\nrec {\n");
        for i in (1..=80).rev() {
            let _ = writeln!(nix, "  c{i} = c{}.sub;", i - 1);
        }
        nix.push_str("  c0 = catalogs.myorg;\n");
        for i in 0..150 {
            let _ = writeln!(
                nix,
                "  s{i} = {{ a = {{ b = {{ pkg = catalogs.myorg.p{i}; }}; }}; }};"
            );
        }
        nix.push_str("  out = c80.leaf;\n}\n");

        let mut expected = BTreeSet::new();
        for i in 0..150 {
            expected.insert(format!("catalogs.myorg.p{i}"));
        }
        expected.insert("catalogs.myorg.*".to_string());
        let mut chain_path = "catalogs.myorg".to_string();
        for _ in 0..80 {
            chain_path.push_str(".sub");
            expected.insert(chain_path.clone());
        }
        expected.insert(format!("{chain_path}.leaf"));

        assert_eq!(refs(&nix, &root_attributes(&["catalogs"])), expected);
    }
}
