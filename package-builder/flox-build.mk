#
# This makefile implements Tom's stepladder from manifest to Nix builds:

# 1. "local" (aka in-situ): sets $out in the environment, invokes the build
#    commands in a subshell (using bash), then turns the $out directory into
#    a Nix package with all outpath references replaced with the real $out
#    and all bin/* commands wrapped with $FLOX_ENV/activate
# 2. "sandbox": invokes that same script from within the runCommand builder,
#    with no network and filesystem access and a fake home directory
# 3. "sandbox with buildCache": does as above, with the build directory
#    persisted across builds
# 4. "staged": splits the builds into stages, each of which can be any of
#    the above, and whose "locked" values are stored as a result symlink or
#    as a storePath within the manifest
#

# Start by checking that the FLOX_ENV environment variable is set and that
# we find the expected manifest.lock file in the FLOX_ENV directory.
ifeq (,$(FLOX_ENV))
  $(error FLOX_ENV not defined)
endif
MANIFEST_LOCK := $(FLOX_ENV)/manifest.lock
ifeq (,$(wildcard $(MANIFEST_LOCK)))
  $(error $(MANIFEST_LOCK) not found)
endif

# Define macros for use in string substitution.
space := $(subst x,,x x)
comma := ,

# Define macro for sanitizing build targets to be represented within
# a Makefile variable name.
define mkVarname =
  $(subst -,_,$(1))
endef

# Substitute Nix store paths for packages required by this Makefile.
__bash := @bash@
__coreutils := @coreutils@
__daemonize := @daemonize@
__findutils := @findutils@
__gitMinimal := @gitMinimal@
__gnugrep := @gnugrep@
__gnused := @gnused@
__gnutar := @gnutar@
__jq := @jq@
__nix := @nix@
__t3 := @t3@

# Access all required utilities by way of variables so that we don't depend
# on anything from the user's PATH in the packaged version of flox. Note that
# the __package_bin macro defined below will first test that the Nix package
# substitution was successful, and if not then it will fall back to finding
# the required tool from the PATH for use in the developer environment.
__package_bin = $(if $(filter @%@,$(1)),$(2),$(1)/bin/$(2))
_bash := $(call __package_bin,$(__bash),bash)
_cat := $(call __package_bin,$(__coreutils),cat)
_chmod := $(call __package_bin,$(__coreutils),chmod)
_comm := $(call __package_bin,$(__coreutils),comm)
_cp := $(call __package_bin,$(__coreutils),cp)
_cut := $(call __package_bin,$(__coreutils),cut)
_daemonize := $(call __package_bin,$(__daemonize),daemonize)
_date := $(call __package_bin,$(__coreutils),date)
_env := $(call __package_bin,$(__coreutils),env)
_find := $(call __package_bin,$(__findutils),find)
_git := $(call __package_bin,$(__gitMinimal),git)
_grep := $(call __package_bin,$(__gnugrep),grep)
_head := $(call __package_bin,$(__coreutils),head)
_id := $(call __package_bin,$(__coreutils),id)
_jq := $(call __package_bin,$(__jq),jq)
_ln := $(call __package_bin,$(__coreutils),ln)
_mkdir := $(call __package_bin,$(__coreutils),mkdir)
_mktemp := $(call __package_bin,$(__coreutils),mktemp)
_mv := $(call __package_bin,$(__coreutils),mv)
_nix_bin := $(call __package_bin,$(__nix),nix)
_nix_store := $(call __package_bin,$(__nix),nix-store)
_pwd := $(call __package_bin,$(__coreutils),pwd)
_readlink := $(call __package_bin,$(__coreutils),readlink)
_realpath := $(call __package_bin,$(__coreutils),realpath)
_rm := $(call __package_bin,$(__coreutils),rm)
_sed := $(call __package_bin,$(__gnused),sed)
_sha256sum := $(call __package_bin,$(__coreutils),sha256sum)
_sort := $(call __package_bin,$(__coreutils),sort)
_stat := $(call __package_bin,$(__coreutils),stat)
_tar := $(call __package_bin,$(__gnutar),tar)
_touch := $(call __package_bin,$(__coreutils),touch)
_t3 := $(call __package_bin,$(__t3),t3) --relative $(if $(NO_COLOR),,--forcecolor)
_tr := $(call __package_bin,$(__coreutils),tr)
_uname := $(call __package_bin,$(__coreutils),uname)

# Identify path to build-manifest.nix, in same directory as this Makefile.
_libexec_dir := $(realpath $(dir $(lastword $(MAKEFILE_LIST))))
ifeq (,$(wildcard $(_libexec_dir)))
  $(error cannot identify flox-package-builder libexec directory)
endif

# Path to Nix expression (NEF) library.
_nef := $(_libexec_dir)/nef
NIXPKGS_LIB_URL ?= @nixpkgsLibUrl@

# Set makefile verbosity based on the value of _FLOX_SUBSYSTEM_VERBOSITY [sic]
# as set in the environment by the flox CLI. First set it to 0 if not defined.
ifeq (,$(_FLOX_SUBSYSTEM_VERBOSITY))
  _FLOX_SUBSYSTEM_VERBOSITY = 0
endif

# Keep the CLI's cache override out of user build scripts. Expand the prefix
# when each recipe runs so the path is never parsed as Make syntax by eval.
unexport _FLOX_NIX_CACHE_HOME
_nix_cache_env = $(if $(value _FLOX_NIX_CACHE_HOME),$(_env) NIX_CACHE_HOME=$$'$(value _FLOX_NIX_CACHE_HOME)' )

# Invoke nix with the required experimental features enabled.
_nix = $(_nix_cache_env)$(_nix_bin) --extra-experimental-features "flakes nix-command fetch-tree" $(intcmp 0,$(_FLOX_SUBSYSTEM_VERBOSITY),--trace-verbose)

# Ensure we use the Nix-provided SHELL.
SHELL := $(_bash) $(intcmp 2,$(_FLOX_SUBSYSTEM_VERBOSITY),-x)

# Identify target O/S.
OS := $(shell $(_uname) -s)

# Nix system
# TODO(nef): we might be passing that around differently (or call nef stuff with --impure)
NIX_SYSTEM_CURRENT := $(shell $(_nix) config show system)
ifeq (,$(NIX_SYSTEM))
  NIX_SYSTEM = $(NIX_SYSTEM_CURRENT)
endif

# Set the default goal to be all builds if one is not specified.
.DEFAULT_GOAL := usage

# Set a default TMPDIR variable if one is not already defined.
TMPDIR ?= /tmp

# Record PWD once, to be used throughout the Makefile.
PWD := $(shell $(_pwd))

# The builder keeps its files in /tmp and $(TMPDIR), which other accounts on
# the machine can write to, so it puts them in a directory of this name that
# only the current user can enter.
_uid := $(shell $(_id) -u)
_user_dirname := flox-$(_uid)

# $(call ensure_private_dir,<dir>) creates <dir> if it is missing, and stops
# make unless <dir> is then a directory, not a symlink, that the current user
# owns and that grants group and other no access. All three facts come from
# one lstat: tests that each stat the path, some following symlinks, would let
# another account swap the entry between them. After that lstat another
# account can no longer replace <dir>, provided <dir>'s parent is sticky, as
# /tmp is, or is itself closed to other accounts. The stat runs in the C locale
# because %F prints a translated file type ("Verzeichnis") where the
# coreutils on PATH have translations. Call it as make reads the
# makefile and not from a recipe, because the clean targets remove files
# beneath PROJECT_TMPDIR and depend on no recipe that could hold the check.
define ensure_private_dir =
$(if $(shell $(_mkdir) -m 0700 $(1) 2>/dev/null; \
    [[ "$$(LC_ALL=C $(_stat) --format=%F:%u:%a $(1) 2>/dev/null)" =~ ^directory:$(_uid):[0-7]?700$$ ]] && echo ok),, \
  $(error Could not use '$(1)' to hold build files. It must be a directory that you own, that is not a symlink, and that has mode 0700. Remove it, or have its owner remove it, and build again))
endef

# Local manifest builds write their output beneath BUILD_OUT_DIR. It is in
# /tmp whatever TMPDIR is, because an output's path has a fixed length (see
# _out_hash_len) and must stay the same from one build to the next.
BUILD_OUT_DIR := /tmp/$(_user_dirname)
$(call ensure_private_dir,$(BUILD_OUT_DIR))

# A local manifest build's output path is "$(BUILD_OUT_DIR)/<hash>-<name>".
# build-manifest.nix replaces that path with the package's store path,
# "/nix/store/<32 chars>-<name>", inside compiled files, which requires the
# two to have the same strlen, so the hash gives up the characters that
# BUILD_OUT_DIR has over "/nix/store".
_out_hash_len := $(shell \
  store=/nix/store; dir=$(BUILD_OUT_DIR); echo $$((32 + $${#store} - $${#dir})))

# Create a project-specific TMPDIR variable so we don't have path clash
# between the same package name built from different project directories.
_user_tmpdir := $(TMPDIR)/$(_user_dirname)
$(call ensure_private_dir,$(_user_tmpdir))
PROJECT_TMPDIR := $(_user_tmpdir)/$(shell echo $(PWD) | $(_sha256sum) | $(_head) -c8)

# Use the wildcard operator to identify builds in the provided $FLOX_ENV.
MANIFEST_BUILDS := $(wildcard $(FLOX_ENV)/package-builds.d/*)

# If NIX_EXPRESSION_REF provided then use it to take inventory of NEF builds.
ifneq (,$(NIX_EXPRESSION_REF))
  # Unique separator string that is unlikely to appear in a filename or path.
  __split = :/:/:

  # Construct list of "<attrPath>:<absDirPath>:<relFilePath>" tuples for known
  # NEF builds, e.g. "my.package:/path/to/.flox/pkgs:my/package.nix" or
  # "my.package:/path/to/.flox/pkgs:my/package/default.nix".
  __nix_expression_build_tuples := $(shell \
    $(_nix) eval \
      --argstr source-ref '$(NIX_EXPRESSION_REF)' \
      --argstr nixpkgs-lib-url '$(NIXPKGS_LIB_URL)' \
      --argstr system '$(NIX_SYSTEM)' \
      --file $(_nef) \
      reflect.attrPaths --json | \
    $(_jq) -r --arg x '$(__split)' \
      '.[] | .attrPathStr + $$x + .relFilePath + $$x + .absDirPath')

  # Iterate through __nix_expression_build_tuples building NIX_EXPRESSION_BUILDS
  # as we define NIX_EXPRESSION_RELFILEPATH_<attrPath> for each build.
  $(foreach _build_and_path,$(__nix_expression_build_tuples),\
    $(eval _attrPath := $(firstword $(subst $(__split), ,$(_build_and_path)))) \
    $(eval NIX_EXPRESSION_BUILDS += $(_attrPath)) \
    $(eval __remain := $(subst $(_attrPath)$(__split),,$(_build_and_path))) \
    $(eval _relFilePath := $(firstword $(subst $(__split), ,$(__remain)))) \
    $(eval _absDirPath := $(subst $(_relFilePath)$(__split),,$(__remain))) \
    $(eval _pvarname = $(call mkVarname,$(_attrPath))) \
    $(eval NIX_EXPRESSION_ABSDIRPATH_$(_pvarname) := $(_absDirPath)) \
    $(eval NIX_EXPRESSION_RELFILEPATH_$(_pvarname) := $(_relFilePath)) \
  )

  # Cleanup temporary variables scoped to above block.
  undefine _attrPath
  undefine _relFilePath
  undefine _absDirPath
  undefine _pvarname
  undefine __remain
  undefine __nix_expression_build_tuples
  undefine __split
endif

# Quick sanity check; if no MANIFEST_BUILDS then what are we doing?
$(if $(MANIFEST_BUILDS),,\
  $(if $(NIX_EXPRESSION_BUILDS),,\
    $(error no manifest or Nix expression builds found in $(FLOX_ENV))))

# Then set them to empty string or "@" based on being greater than 0, 1, or 2.
$(eval _V_ = $(intcmp 0,$(_FLOX_SUBSYSTEM_VERBOSITY),,@))
$(eval _VV_ = $(intcmp 1,$(_FLOX_SUBSYSTEM_VERBOSITY),,@))
$(eval _VVV_ = $(intcmp 2,$(_FLOX_SUBSYSTEM_VERBOSITY),,@))

# Define a usage target to provide a helpful message when no target is specified.
.PHONY: usage
usage:
	@echo "Usage: make -f $(lastword $(MAKEFILE_LIST)) [TARGET]"
	@echo "Targets:"
	@echo "  build: build all packages"
	@echo "  build/[pname]: build the specified package"
	@echo "  eval: resolve Nix expression builds to their derivation paths without building"
	@echo "  clean: clean all build artifacts"
	@echo "  clean/[pname]: clean build artifacts for the specified package"

# Verify certain prerequisites and touch a timestamped file to
# act as a root prerequisite before kicking off the build DAG. Accepts
# BUILD_RESULT_FILE (the `build` goal) or EVAL_RESULT_FILE (the `eval`
# goal, which stops at the NEF eval and never builds a package).
# BUILDTIME_NIXPKGS_URL is always required; EXPRESSION_BUILD_NIXPKGS_URL is
# required only once a Nix expression build has been discovered, since
# nothing else reads it.
.PHONY: $(PROJECT_TMPDIR)/check-build-prerequisites
$(PROJECT_TMPDIR)/check-build-prerequisites:
	@# At least one of BUILD_RESULT_FILE or EVAL_RESULT_FILE must be defined.
	$(if $(or $(BUILD_RESULT_FILE),$(EVAL_RESULT_FILE)),, \
	  $(error neither BUILD_RESULT_FILE nor EVAL_RESULT_FILE defined))
	$(if $(BUILD_RESULT_FILE),$(if $(wildcard $(BUILD_RESULT_FILE)),, \
	  $(error BUILD_RESULT_FILE $(BUILD_RESULT_FILE) not found)))
	$(if $(EVAL_RESULT_FILE),$(if $(wildcard $(EVAL_RESULT_FILE)),, \
	  $(error EVAL_RESULT_FILE $(EVAL_RESULT_FILE) not found)))
	@# CATALOG_LOCKFILE is the catalog lock consumed by NEF evals. The flox
	@# CLI reads a committed .flox/catalog.lock or resolves a fresh lock,
	@# then materializes the catalog tree into a temporary builder file.
	@# It cleans up that file and passes its absolute path in;
	@# the package builder only hands the file to the NEF evals, and
	@# requires it whenever the project has Nix expression builds.
	@# The value is an absolute whitespace-free temporary path, so it never
	@# carries whitespace into make's word-splitting positions — the
	@# $(wildcard) here and the eval rule's prerequisite list. A project
	@# path with whitespace never appears in either.
	$(if $(NIX_EXPRESSION_BUILDS),$(if $(CATALOG_LOCKFILE),,$(error CATALOG_LOCKFILE not defined)))
	$(if $(NIX_EXPRESSION_BUILDS),$(if $(wildcard $(CATALOG_LOCKFILE)),, \
	  $(error CATALOG_LOCKFILE $(CATALOG_LOCKFILE) not found)))
	@# Check that the BUILDTIME_NIXPKGS_URL and EXPRESSION_BUILD_NIXPKGS_URL are
	@# defined. Only Nix expression builds read the latter, so require it under
	@# the same condition as CATALOG_LOCKFILE above.
	$(if $(BUILDTIME_NIXPKGS_URL),,$(error BUILDTIME_NIXPKGS_URL not defined))
	$(if $(NIX_EXPRESSION_BUILDS),$(if $(EXPRESSION_BUILD_NIXPKGS_URL),, \
	  $(error EXPRESSION_BUILD_NIXPKGS_URL not defined)))
	@# Check that the FLOX_ENV_CACHE is defined, and create it because the
	@# activate script requires --env-cache to be an existing directory.
	$(if $(FLOX_ENV_CACHE),,$(error FLOX_ENV_CACHE not defined))
	@$(_mkdir) -p $(FLOX_ENV_CACHE)
	@$(_mkdir) -p $(@D)
	@$(_touch) $@

# The `nix build` command will attempt a rebuild in every instance,
# and we will presumably want `flox build` to do the same. However,
# we cannot just mark the various build targets as PHONY because they
# must be INTERMEDIATE to prevent `flox build foo` from rebuilding
# `bar` and `baz` as well (unless of course it was a prerequisite).
# So we instead derive the packages to be force-rebuilt from the special
# MAKECMDGOALS variable if defined, and otherwise rebuild them all.
# XXX Still used?
BUILDGOALS = $(if $(MAKECMDGOALS),$(MAKECMDGOALS),$(notdir $(MANIFEST_BUILDS)))
$(foreach _build,$(BUILDGOALS),\
  $(eval _pname = $(notdir $(_build)))\
  $(eval _pvarname = $(call mkVarname,$(_pname))) \
  $(foreach _buildtype,local sandbox,\
    $(eval .PHONY: $(_pvarname)_$(_buildtype)_build) \
    $(eval $(_pvarname)_$(_buildtype)_build: $(PROJECT_TMPDIR)/check-build-prerequisites)))

# Template for setting variables common to manifest and NEF builds.
define COMMON_BUILD_VARS_template =
  # N.B. _pname will have been set to the correct value before calling.

  # BUILD_OUTPUTS is used to track all known manifest and NEF build outputs,
  # and is used to rewrite ${output} references within the build script.
  $(eval BUILD_OUTPUTS += $(_pname))

  # We want to create build-specific variables, and variable names cannot
  # have "-" in them so we create a version of the build "pname" replacing
  # this with "_" for use in variable names.
  $(eval _pvarname = $(call mkVarname,$(_pname)))
  # Define build-specific result symlink basename.
  $(eval $(_pvarname)_result = result-$(_pname))
  # Compute stable string of _out_hash_len characters for use in stable path
  # generation based on hash of pname, current working directory and FLOX_ENV.
  $(eval $(_pvarname)_hash = $(shell ( \
    ( echo $(_pname) $(PWD) ) | $(_sha256sum) | $(_head) -c$(_out_hash_len))))
  # And while we're at it, set a temporary basename in PROJECT_TMPDIR which
  # is a directory based on hash of pwd.
  $(eval $(_pvarname)_tmpBasename = $(PROJECT_TMPDIR)/$(_pname))

  # Create a target for cleaning up the temporary directory.
  .PHONY: clean/$(_pname)
  clean/$(_pname):
	-$(_V_) if [ -d "$($(_pvarname)_tmpBasename)" ]; then \
	  $(_find) $($(_pvarname)_tmpBasename) -type d -exec $(_chmod) +w {} \; && \
	  $(_rm) -rf $($(_pvarname)_tmpBasename); \
	fi

  clean_targets += clean/$(_pname)

  # Create target-specific variables for constructing the JSON output to be
  # returned from the builds.
  $(eval $(_pvarname)_evalJSON = $($(_pvarname)_tmpBasename)/eval.json)
  $(eval $(_pvarname)_buildJSON = $($(_pvarname)_tmpBasename)/build.json)
  $(eval $(_pvarname)_buildMetaJSON = $($(_pvarname)_tmpBasename)/build-meta.json)
  $(eval $(_pvarname)_evalResultJSON = $($(_pvarname)_tmpBasename)/eval-result.json)

  # Create a temporary file for collecting log output from the build.
  $(eval $(_pvarname)_logfile = $($(_pvarname)_tmpBasename)/build.log)

  # For manifest builds only, we need to render a version of the build script
  # with package prerequisites replaced with their corresponding outpaths,
  # and we create that at a stable temporary path so that we only perform Nix
  # rebuilds when necessary.
  $(eval $(_pvarname)_buildScript = $($(_pvarname)_tmpBasename)/build.bash)

  # For manifest builds only, we need to invoke the version command once and
  # save the results of that command in a temporary file unique to the build.
  $(eval $(_pvarname)_versionCommandScript = $($(_pvarname)_tmpBasename)/version-command)
  $(eval $(_pvarname)_versionFile = $($(_pvarname)_tmpBasename)/version)

  # Perform post-build checks common to all build modes.
  .INTERMEDIATE: $(_pvarname)_CHECK_RESULT_LINKS
  $(_pvarname)_CHECK_RESULT_LINKS: $($(_pvarname)_buildJSON)
	@# Confirm that we see symlinks for all the expected build outputs.
	$$(eval _build_outputs = $$(shell $(_jq) -r ' \
	  .[0] | .outputs | to_entries | map ( \
	    ( if .key == "out" then "$($(_pvarname)_result)" else "$($(_pvarname)_result)-\(.key)" end ) as $$$$link | \
	    "\($$$$link),\(.value)" \
	  )[]' $$<))
	$$(foreach _build,$$(_build_outputs), \
	  $$(eval _link = $$(word 1,$$(subst $$(comma), ,$$(_build)))) \
	  $$(eval _store_path = $$(word 2,$$(subst $$(comma), ,$$(_build)))) \
	  $$(if $$(wildcard $$(_link)), \
	    $$(if $$(filter $$(_store_path),$$(shell $(_readlink) $$(_link))), \
	      $$(eval $(_pvarname)_resultLinks += "$(PWD)/$$(_link)":"$$(_store_path)"), \
	      $$(error $$(_link) of $$(_build) does not point to expected store path: $$(_store_path))), \
	    $$(error $$(_link) of $$(_build) does not exist)))
	@# Having confirmed the links, create the $(_pvarname)_resultLinks_json
	@# variable used to construct build-meta.json in the form of a json string
	@# like '{ "result-link1":"store-path1","result-link2":"store-path2",... }'.
	@# Entries are space-separated, but $(PWD) may itself contain spaces, so
	@# only replace the space between the closing and opening quotes.
	$$(eval $(_pvarname)_resultLinks_json = \
	  { $$(subst "$$(space)","$$(comma)",$$($(_pvarname)_resultLinks)) })

endef

# Process common vars for NEF and manifest builds first in order to populate
# BUILD_OUTPUTS for the benefit of the MANIFEST_BUILD_DEPENDS_template later.
$(foreach _pname,$(NIX_EXPRESSION_BUILDS) $(notdir $(MANIFEST_BUILDS)), \
  $(eval $(call COMMON_BUILD_VARS_template)))

# Scan for "${package}" references within the build instructions and add
# target prerequisites for any inter-package prerequisites, letting make
# flag any circular dependencies encountered along the way.
define MANIFEST_BUILD_DEPENDS_template =
  $(eval _pvarname = $(call mkVarname,$(notdir $(build))))

  # Iterate over each possible {build,package} pair looking for references to
  # ${package} in the build script, being careful to avoid looking for references
  # to the package in its own build. If found, declare dependency from the build
  # script to the package. Note that package can either imply the default output
  # (e.g. ${curl}) or explicitly specify an output (e.g. ${curl.bin}).
  $(foreach _output,$(filter-out $(notdir $(build)),$(BUILD_OUTPUTS)), \
    $(if $(shell $(_grep) '\$${$(_output)[.}]' $(build)), \
      $(eval _ovarname = $(subst -,_,$(_output))) \
      $(eval $(_pvarname)_deps_buildMetaJSON_files += $($(_ovarname)_buildMetaJSON)) \
      $($(_pvarname)_buildScript): $($(_ovarname)_buildMetaJSON)
    )
  )
endef

# Call MANIFEST_BUILD_DEPENDS_template to populate the build DAG.
$(foreach build,$(MANIFEST_BUILDS), \
  $(eval $(call MANIFEST_BUILD_DEPENDS_template)))

# The method of calling the sandbox differs based on O/S. Define
# PRELOAD_VARS to denote the correct way.
ifeq (Darwin,$(OS))
  PRELOAD_VARS = DYLD_INSERT_LIBRARIES=$(_libexec_dir)/libsandbox.dylib
else
  ifeq (Linux,$(OS))
    PRELOAD_VARS = LD_PRELOAD=$(_libexec_dir)/libsandbox.so
  else
    $(error unknown OS: $(OS))
  endif
endif

# Define a template target for cleaning up result symlinks
# NOTE: the commented lines to delete the associated store paths
#       are a temporary fix for flox#3017 where daemonized
#       `nix store delete` calls trigger a Nix bug and cause the `flox build`
#       command to fail.
define CLEAN_result_link_template =
  # Note that this template is evaluated at Makefile compilation time,
  # but is only called for the clean target, for which that's
  # a fine time to test for the existence of symlinks and storepaths,
  # so we can use GNU make functions to interrogate the filesystem
  # and create nicely formatted targets customized for each result link.

  # The builtin realpath function returns the empty string when the
  # result is a dangling symlink.
  # $(eval _storePath = $(realpath $(1)))

  .PHONY: clean_result_link/$(1)
  clean_result_link/$(1):
	-$(_V_) $(_rm) -f $(1)

  # .PHONY: clean_result_storepath/$(1)
  # clean_result_storepath/$(1): clean_result_link/$(1)
  #	$(_V_) $(_daemonize) $(_nix) store delete $(_storePath)

  clean/$(_pname): clean_result_link/$(1)
    # $(if $(_storePath),clean_result_storepath/$(1))
endef

# The manifest build strives to achieve reproducibility by first redacting
# the environment of variables actively managed by the Flox environment.
# We do this not only because we can rely on the Flox environment to set
# these variables to their correct values, but also because we want to
# avoid embedding untracked environment variables that were present at the
# time of the build.

# The following variables are used to track the set of variables to be redacted
# from the environment prior to kicking off a manifest build.
# TODO: move the clearing of variables to "activate --mode build"
FLOX_MANAGED_ENV_VARS = \
  FLOX_ACTIVATE_TRACE FLOX_ENV_DIRS \
  INFOPATH CPATH PKG_CONFIG_PATH ACLOCAL_PATH XDG_DATA_DIRS \
  LD_AUDIT GLIBC_TUNABLES DYLD_FALLBACK_LIBRARY_PATH \
  PYTHONPATH PIP_CONFIG_FILE RUST_SRC_PATH JUPYTER_PATH LD_FLOXLIB_FILES_PATH
QUOTED_ENV_DISALLOW_ARGS = \
  $(foreach _arg,$(sort $(FLOX_MANAGED_ENV_VARS)),-u "$(_arg)")

# The following template renders targets for the in-situ build mode.
define BUILD_local_template =
  $(eval _virtualSandbox = $(filter-out null off,$(_sandbox)))

  # Our aim in performing a manifest build is to replicate as closely as
  # possible the experience of running those same build script commands
  # from within an interactive `flox activate -m dev` shell (i.e. using
  # the "develop" environment), but we also need to provide a way to avoid
  # having to materialize compilers and tools not required at runtime, and
  # our approach for addressing this issue is the following:

  # 1. create "build-wrapper" environments for each build, customized to only
  #    include packages as found in the "runtime-packages" manifest attribute
  # 2. perform the build using the "develop" environment
  # 3. replace all references to the "develop" environment path with that of
  #    the "build-wrapper" environment

  # The easiest and most reliable way to replace those references (i.e. without
  # resorting to the use of tools like patchelf) is by way of a binary string
  # substitution, which carries the requirement that the paths involved in the
  # substitution must be of the same length. In other words, the path to the
  # "develop" environment _used for the build_ must have the same length as the
  # path to the "build-wrapper" environment.

  # We accomplish this by performing the build using a _copy_ of the "develop"
  # environment found in a path with the same strlen as the "build-wrapper"
  # environment, so that following a successful build we can replace references
  # to the former with the latter as we copy the output to its final path.

  # A grouped target rule (&:): one execution of the recipe produces both
  # files. An ordinary multi-target rule would run the recipe once per
  # target, which the .PHONY marking would otherwise turn into two
  # executions per invocation.
  .PHONY: $(_pvarname)_out $($(_pvarname)_logfile)
  $(_pvarname)_out $($(_pvarname)_logfile) &: $($(_pvarname)_buildScript) $($(_pvarname)_versionFile)
	@# $(if $(FLOX_INTERPRETER),,$$(error FLOX_INTERPRETER not defined))
	@#
	@# Create a copy of the "develop" environment at a storepath with the
	@# same length as the "build-wrapper". N.B.: the "build-wrapper"
	@# environment bears the name "environment-build-$(_pname)" and
	@# strlen("environment") == strlen("developcopy").
	$$(eval $(_pvarname)_develop_copy_env = \
	  $$(shell $$(_nix) store add --name "developcopy-build-$(_pname)" $(FLOX_ENV)))
	@#
	@# Throw error if the temporary build wrapper env path is empty.
	$$(if $$($(_pvarname)_develop_copy_env),, \
	  $$(error could not create copy of develop environment in store))
	@#
	@# Read the version file to compute the temporary outpath for
	@# the build, which is based on the package name and version.
	$$(eval $(_pvarname)_version = $$(file < $($(_pvarname)_versionFile)))
	$$(eval $(_pvarname)_name = $(_pname)-$$($(_pvarname)_version))
	@#
	@# The hash length accounts for BUILD_OUT_DIR so the temporary path
	@# and the final store path have the same length.
	$$(eval $(_pvarname)_tmp_out = $(BUILD_OUT_DIR)/$($(_pvarname)_hash)-$$($(_pvarname)_name))
	@#
	@# Actually perform the build using the temporary build wrapper.
	@#
	@# Start by cleaning up after any previous build attempts.
	@echo "Building $$($(_pvarname)_name) in local mode"
	$(_VV_) if [ -e "$$($(_pvarname)_tmp_out)" ]; then \
	  $(_find) $$($(_pvarname)_tmp_out) -type d -exec $(_chmod) +w {} \; && \
	  $(_rm) -rf $$($(_pvarname)_tmp_out); \
	fi
	@#
	@# The virtual-sandbox preload is injected here, immediately before the
	@# build script's bash, rather than on the front `env`. If it were set on
	@# the front `env` it would be inherited by `activate` and the `t3` trace
	@# wrapper too, and those come from FLOX_INTERPRETER (not the build
	@# closure), so every access they make would be flagged as out-of-closure.
	@# Setting it right at the script's bash invocation means dyld/ld load
	@# libsandbox only into bash and the build commands it spawns, so the
	@# sandbox sees the build itself and not the machinery that launched it.
	@#
	@# FLOX_SANDBOX_ALLOW_DIRS lists paths that are legitimate but not part of
	@# the develop environment's recorded closure (requisites.txt), namely:
	@#   - $(__bash): the build interpreter itself, a pinned, fixed
	@#     store path whose own startup self-accesses would otherwise be
	@#     flagged.
	@#   - $($(_pvarname)_buildDeps): the output store paths of other manifest
	@#     builds this one depends on via $${other-build}. They are declared,
	@#     reproducible dependencies, so a staged build reading a prior stage's
	@#     output must be allowed.
	@# Both are space-separated and passed as a single quoted value, which is
	@# exactly the format libsandbox tokenizes.
	@#
	@# FLOX_SANDBOX_ALLOW carries the build's `sandbox-allow` manifest entries
	@# (glob patterns, e.g. "~/.npm/**"). Unlike FLOX_SANDBOX_ALLOW_DIRS these
	@# are fnmatch'd, and they are user-declared exceptions so libsandbox allows
	@# them silently. The value is space-joined and run through jq's @sh, so it
	@# is already a safely shell-quoted token: it must NOT be wrapped in
	@# additional quotes here (@sh single-quotes it, which also stops the shell
	@# expanding ~ or globbing *, leaving libsandbox to interpret the patterns).
	@# As a result of the space delimiter, individual patterns cannot contain
	@# spaces; this is documented for the `sandbox-allow` manifest field.
	@#
	@# --env-cache is provided by the CLI so that the interpreter's
	@# profile.d scripts write generated state (e.g. pip.ini) to this
	@# build's environment cache.
	$(_V_) $(_env) $$(QUOTED_ENV_DISALLOW_ARGS) out=$$($(_pvarname)_tmp_out) \
	  $(FLOX_INTERPRETER)/activate --env $$($(_pvarname)_develop_copy_env) \
	    --env-cache $(FLOX_ENV_CACHE) \
	    --mode build --skip-hook-on-activate --env-project $(PWD) -- \
	    $(_t3) $($(_pvarname)_logfile) -- \
	    $(if $(_virtualSandbox),$(_env) $(PRELOAD_VARS) FLOX_SRC_DIR=$(PWD) FLOX_SANDBOX_ALLOW_DIRS="$(__bash) $$($(_pvarname)_buildDeps)" FLOX_SANDBOX_ALLOW=$(_sandbox_allow) FLOX_VIRTUAL_SANDBOX=$(_sandbox)) \
	    $(_bash) -e $$<
	@#
	@# Finally, rewrite references to temporary build wrapper in "out",
	@# making sure to return the substituted output to the same location
	@# in which it was built.
	@#
	@# Copy the tree, then rewrite only the files and symlink targets that
	@# contain the path. Streaming the tree through cpio's newc format
	@# silently dropped every file of 4 GiB or more.
	@#
	$(_VV_) if [ -d "$$($(_pvarname)_tmp_out)" ]; then \
	  set -o pipefail && \
	  $(_mkdir) -p $$($(_pvarname)_tmp_out).new && \
	  $(_cp) -a $$($(_pvarname)_tmp_out)/. $$($(_pvarname)_tmp_out).new && \
	  $(_chmod) -R u+w $$($(_pvarname)_tmp_out).new && \
	  ( cd $$($(_pvarname)_tmp_out) && \
	    { $(_grep) -rlZF -e "$$($(_pvarname)_develop_copy_env)" . || [ $$$$? -eq 1 ]; } | \
	    while IFS= read -r -d '' f; do \
	      $(_sed) --binary "s%$$($(_pvarname)_develop_copy_env)%$$($(_pvarname)_build_wrapper_env)%g" \
	        < "$$$$f" > "$$($(_pvarname)_tmp_out).new/$$$$f" && \
	      $(_touch) -r "$$$$f" "$$($(_pvarname)_tmp_out).new/$$$$f" || exit 1; \
	    done && \
	    $(_find) . -type l -print0 | \
	    while IFS= read -r -d '' f; do \
	      t="$$$$($(_readlink) "$$$$f")" || exit 1; \
	      case "$$$$t" in \
	        *"$$($(_pvarname)_develop_copy_env)"*) \
	          $(_ln) -sfn "$$$${t//"$$($(_pvarname)_develop_copy_env)"/"$$($(_pvarname)_build_wrapper_env)"}" \
	            "$$($(_pvarname)_tmp_out).new/$$$$f" && \
	          $(_touch) -h -r "$$$$f" "$$($(_pvarname)_tmp_out).new/$$$$f" || exit 1;; \
	      esac; \
	    done ) && \
	  $(_find) $$($(_pvarname)_tmp_out) -type d -exec $(_chmod) +w {} \; && \
	  $(_rm) -rf $$($(_pvarname)_tmp_out) && \
	  $(_mv) $$($(_pvarname)_tmp_out).new $$($(_pvarname)_tmp_out); \
	fi

  # Having built the package to $$($(_pvarname)_tmp_out) outside of Nix, call
  # build-manifest.nix to turn it into a Nix package.
  .PHONY: $($(_pvarname)_buildJSON)
  $($(_pvarname)_buildJSON): $(_pvarname)_out
	$(_V_) $$(_nix) build -L --file $(_libexec_dir)/build-manifest.nix \
	  --argstr pname "$(_pname)" \
	  --argstr version "$$($(_pvarname)_version)" \
	  --argstr flox-env "$(FLOX_ENV)" \
	  --argstr nixpkgs-url '$(BUILDTIME_NIXPKGS_URL)' \
	  --argstr build-wrapper-env "$$($(_pvarname)_build_wrapper_env)" \
	  --argstr install-prefix "$$($(_pvarname)_tmp_out)" \
	  $$(if $$($(_pvarname)_buildDeps),--arg buildDeps '[$$($(_pvarname)_buildDeps)]') \
	  --out-link "result-$(_pname)" \
	  --json '^*' > $$@

  # Import the build log into the Nix store.
  $($(_pvarname)_result)-log: $($(_pvarname)_logfile)
	$(_V_) $$(_nix) build -L $$$$($$(_nix) store add-file $$(shell $(_realpath) $$<)) --out-link $$@

  # Recall that the $(_pvarname)_CHECK_BUILD target as declared in the
  # MANIFEST_BUILD_template validates that the build is sane.

  # Assemble the final build metadata.
  $($(_pvarname)_buildMetaJSON): $($(_pvarname)_buildJSON) $($(_pvarname)_result)-log $(_pvarname)_CHECK_BUILD
	$(_V_) $(_jq) \
	  --arg name "$$($(_pvarname)_name)" \
	  --arg pname "$(_pname)" \
	  --arg version "$$($(_pvarname)_version)" \
	  --arg system "$(NIX_SYSTEM)" \
	  --slurpfile manifest "$(MANIFEST_LOCK)" \
	  --arg log "$(shell $(_readlink) $($(_pvarname)_result)-log)" \
	  --argjson resultLinks '$$($(_pvarname)_resultLinks_json)' \
	  '($$$$manifest[0].manifest.build."$(_pname)" | with_entries(select(.key == "description" or .key == "license"))) * { "outputsToInstall":["out"] } as $$$$meta | .[0] * { name:$$$$name, pname:$$$$pname, system:$$$$system, version:$$$$version, log:$$$$log, resultLinks:$$$$resultLinks, meta:$$$$meta }' $$< > $$@
	@echo "Completed build of $$($(_pvarname)_name) in local mode" && echo ""

endef

# The following template renders targets for the sandbox build mode.
define BUILD_nix_sandbox_template =
  # If set, the DISABLE_BUILDCACHE variable will cause the build to omit the
  # build cache.  This is used for (at least) publish.
  $(eval _do_buildCache = $(if $(DISABLE_BUILDCACHE),,true))

  # 'git ls-files' will list all _tracked_ files **including deleted files**.
  # Consequently, when we try to create a tarball with all files listed by
  # 'git ls-files' we may attempt packing files that are actually deleted.
  # To avoid this, we filter out deleted files.
  # Because 'git ls-files' does not have a flag to filter deleted files,
  # but allows to _only_ show deleted files, use 'comm' to do the filtering for
  # us.
  $(eval $(_pvarname)_src_list = $($(_pvarname)_tmpBasename)/src-list)
  .PHONY: $($(_pvarname)_src_list)
  $($(_pvarname)_src_list): $(PROJECT_TMPDIR)/check-build-prerequisites
	$(_comm) -23z <($(_git) ls-files -cz | $(_sort) -z) <($(_git) ls-files -dz | $(_sort) -z) > $$@

  # The sourceTarball value needs to be stable when nothing changes across
  # builds, so we create a tarball at a stable temporary path and pass that
  # to the derivation instead.
  $(eval $(_pvarname)_src_tar = $($(_pvarname)_tmpBasename)/src.tar)
  .PHONY: $($(_pvarname)_src_tar)
  $($(_pvarname)_src_tar): $($(_pvarname)_src_list)
	$(_V_) $(_tar) -cf $$@ --no-recursion --null --files-from $$<

  # The buildCache value needs to be similarly stable when nothing changes across
  $(eval $(_pvarname)_buildCache = $($(_pvarname)_tmpBasename)/buildCache.tar)
  .PHONY: $($(_pvarname)_buildCache)
  $($(_pvarname)_buildCache): $(PROJECT_TMPDIR)/check-build-prerequisites
	-$(_V_) $(_rm) -f $$@
	@# If a previous buildCache exists, then copy, don't link to the
	@# previous buildCache because we want nix to import it as a
	@# content-addressed input rather than an ever-changing series
	@# of storePaths. And if it does not exist, then create a new
	@# tarball containing only a single file indicating the time that
	@# the buildCache was created to differentiate it from other
	@# prior otherwise-empty buildCaches. The marker needs nanosecond
	@# resolution: tar records whole-second mtimes, so a seconds-granular
	@# marker makes two caches initialized within the same second
	@# byte-identical, and nix then reuses the previous build's output
	@# instead of rebuilding.
	$(_VV_) if [ -f "$($(_pvarname)_result)-buildCache" ]; then \
	  $(_cp) $($(_pvarname)_result)-buildCache $$@; \
	else \
	  tmpdir=$$$$($(_mktemp) -d); \
	  echo "Build cache initialized on $$$$($(_date) '+%Y-%m-%dT%H:%M:%S.%N')" > $$$$tmpdir/.buildCache.init; \
	  $(_tar) -cf $$@ -C $$$$tmpdir .buildCache.init; \
	  $(_find) $$$$tmpdir -type d -exec $(_chmod) +w {} \; && \
	  $(_rm) -rf $$$$tmpdir; \
	fi

  # Create a target for cleaning up the buildCache result symlink and store path.
  $(eval $(call CLEAN_result_link_template,$($(_pvarname)_result)-buildCache))

  # Perform the build, creating the JSON output as a result.
  .PHONY: $($(_pvarname)_buildJSON)
  $($(_pvarname)_buildJSON): $($(_pvarname)_buildScript) $($(_pvarname)_versionFile) $($(_pvarname)_src_tar) \
    $(if $(_do_buildCache),$($(_pvarname)_buildCache))
	@# Read the version file to compute the temporary outpath for
	@# the build, which is based on the package name and version.
	$$(eval $(_pvarname)_version = $$(file < $($(_pvarname)_versionFile)))
	$$(eval $(_pvarname)_name = $(_pname)-$$($(_pvarname)_version))
	@echo "Building $$($(_pvarname)_name) in Nix sandbox (pure) mode"
	@# If a previous buildCache exists then move it out of the way
	@# so that we can detect later if it has been updated.
	$(_VV_) if [ -n "$(_do_buildCache)" ] && [ -f "$($(_pvarname)_result)-buildCache" ]; then \
	  $(_rm) -f "$($(_pvarname)_result)-buildCache.prevOutPath"; \
	  $(_readlink) "$($(_pvarname)_result)-buildCache" > "$($(_pvarname)_result)-buildCache.prevOutPath"; \
	fi
	$(_V_) $$(_nix) build -L --file $(_libexec_dir)/build-manifest.nix \
	  --argstr pname "$(_pname)" \
	  --argstr version "$$($(_pvarname)_version)" \
	  --argstr srcTarball "$($(_pvarname)_src_tar)" \
	  --argstr flox-env "$(FLOX_ENV)" \
	  --argstr nixpkgs-url '$(BUILDTIME_NIXPKGS_URL)' \
	  --argstr build-wrapper-env "$$($(_pvarname)_build_wrapper_env)" \
	  $$(if $$($(_pvarname)_buildDeps),--arg buildDeps '[$$($(_pvarname)_buildDeps)]') \
	  --argstr buildScript "$($(_pvarname)_buildScript)" \
	  $(if $(_do_buildCache),--argstr buildCache "$($(_pvarname)_buildCache)") \
	  --out-link "result-$(_pname)" \
	  --json '^*' > $$@

  # Recall that the $(_pvarname)_CHECK_BUILD target as declared in the
  # MANIFEST_BUILD_template validates that the build is sane.

  $($(_pvarname)_buildMetaJSON): $($(_pvarname)_buildJSON) $(_pvarname)_CHECK_BUILD
	$(_V_) $(_jq) \
	  --arg name "$$($(_pvarname)_name)" \
	  --arg pname "$(_pname)" \
	  --arg version "$$($(_pvarname)_version)" \
	  --arg system "$(NIX_SYSTEM)" \
	  --slurpfile manifest "$(MANIFEST_LOCK)" \
	  --argjson resultLinks '$$($(_pvarname)_resultLinks_json)' \
	  '($$$$manifest[0].manifest.build."$(_pname)" | with_entries(select(.key == "description" or .key == "license"))) * { "outputsToInstall":["out"] } as $$$$meta | .[0] * { name:$$$$name, pname:$$$$pname, system:$$$$system, version:$$$$version, log:.[0].outputs.log, resultLinks:$$$$resultLinks, meta:$$$$meta }' $$< > $$@
	@echo "Completed build of $$($(_pvarname)_name) in Nix sandbox mode" && echo ""
	@# Check to see if a new buildCache has been created, and if so then go
	@# ahead and run 'nix store delete' on the previous cache, keeping in
	@# mind that the symlink will remain unchanged in the event of an
	@# unsuccessful build.
	$(_VV_) if [ -n "$(_do_buildCache)" ]; then \
	  if [ -f "$($(_pvarname)_result)-buildCache" ] && [ -f "$($(_pvarname)_result)-buildCache.prevOutPath" ]; then \
	    if [ $$$$($(_readlink) "$($(_pvarname)_result)-buildCache") != $$$$($(_cat) "$($(_pvarname)_result)-buildCache.prevOutPath") ]; then \
	      $(_daemonize) $$(_nix) store delete \
	        $$$$($(_cat) "$($(_pvarname)_result)-buildCache.prevOutPath"); \
	    fi; \
	  fi; \
	  $(_rm) -f "$($(_pvarname)_result)-buildCache.prevOutPath"; \
	fi

endef

# The following jq script reads a list of build-meta.json files for the
# purpose of rendering a set of "-e 's%pkgname.output%/nix/store/...%g'"
# arguments suitable for use with sed.
define JSON_OUTPUTS_TO_SED_ARGS_jq =
  .pname as $$pname |
  .outputs | to_entries | map (
    " -e " + ("s%\\$$$${\($$pname).\(.key)}%\(.value)%g" | @sh) +
    (
      if .key == "out" then (
        " -e " + ("s%\\$$$${\($$pname)}%\(.value)%g" | @sh)
      ) else "" end
    )
  )[]
endef

# The following jq script parses the JSON representation of the version
# string and converts it to a command that can be immediately evaluated
# by the shell prior to being represented as a Makefile variable. This is
# particularly relevant in the case that people attempt to set a version
# using a command like "echo $(whoami)", and you want the shell to invoke
# the command before make gets a chance of attempting to evaluate it as an
# [undefined] variable.
#
# The JSON version variable can take the form of a string like "1.2.3",
# or it can be a single-element object like {"file": "VERSION"} or
# {"command": "echo $(whoami)"}. This script converts these to strings
# "echo 1.2.3", "cat VERSION" and "echo $(whoami)", respectively so
# that the shell can then evaluate any variable expansions immediately
# as it invokes the commands.
#
define JSON_VERSION_TO_COMMAND_jq =
  (.manifest.build."\($$pname)".version // "0.0.0") | (
    if type == "object" then (
      to_entries[] | \
      if .key == "file" then "$(_cat) -- \(.value | @sh)" else (
        if .key == "command" then (
          "$(FLOX_ENV)/activate --mode build --skip-hook-on-activate --env $(FLOX_ENV) -c \(.value | @sh)"
        ) else (
          "unknown version type: \(.key)" | halt_error(1)
        ) end
      ) end
    ) else "echo \(. | @sh)" end
  )
endef

# The following template selects between the local and nix_sandbox
# modes for rendering manifest build targets.
define MANIFEST_BUILD_template =
  # build mode passed as $(1)
  $(eval _build_mode = $(1))

  # We want to create build-specific variables, and variable names cannot
  # have "-" in them so we create a version of the build "pname" replacing
  # this with "_" for use in variable names.
  $(eval _pvarname = $(call mkVarname,$(_pname)))

  # The `eval` goal resolves a Nix expression build to a derivation path; a
  # manifest build has no derivation to resolve, so it refuses by name
  # rather than failing with "no rule to make target" when a manifest build
  # is named.
  $($(_pvarname)_evalResultJSON): $(PROJECT_TMPDIR)/check-build-prerequisites
	$(_VV_) echo "ERROR: '$(_pname)' is a manifest build; the eval goal resolves Nix expression builds only" 1>&2; exit 1

  # By the time this rule will be evaluated all of its package dependencies
  # will have been added to the set of rule prerequisites in $^, using their
  # "safe" name (with "-" characters replaced with "_"), and these targets
  # will have successfully built the corresponding result-$(_pname) symlinks.
  # Iterate through this list, replacing all instances of "${package}" with the
  # corresponding storePath as identified by the result-* symlink.
  .PHONY: $($(_pvarname)_buildScript)
  $($(_pvarname)_buildScript): $(build) $(PROJECT_TMPDIR)/check-build-prerequisites
	@# Identify _at runtime_ the build wrapper environment with which
	@# to wrap the contents of bin, sbin.
	$$(eval $(_pvarname)_build_wrapper_env = $$(strip \
	  $$(if $$(FLOX_ENV_OUTPUTS), \
	    $$(shell $(_jq) -n -r \
	      --argjson results '$$(FLOX_ENV_OUTPUTS)' \
	      '$$$$results."build-$(_pname)"') \
	    $$(if $$(filter 0,$$(.SHELLSTATUS)),,$$(error could not identify build wrapper env for $(_pname))), \
	    $$$$(error FLOX_ENV_OUTPUTS not defined))))
	@# Variable for providing buildDependencies derived in the DEPENDS step
	@# to the Nix expression.
	$$(eval $(_pvarname)_buildMetaJSON_files = $$(wildcard $$($(_pvarname)_deps_buildMetaJSON_files)))
	$$(eval $(_pvarname)_buildDeps = $$(if $$($(_pvarname)_buildMetaJSON_files), \
	  $$(sort $$(shell $(_jq) -s -r '(map(.outputs[])[])' $$($(_pvarname)_buildMetaJSON_files)))))
	$(_V_) $(_mkdir) -p $$(@D)
	@echo "Rendering $(_pname) build script to $$@"
	@# Always echo lines in the build script as they are invoked.
	$(_V_) echo "set -x" > $$@.new
	$(_V_) $(_cat) $$< >> $$@.new
	$$(eval _sed_args =)
	$$(foreach _buildMetaJSON,$$(filter-out $(build) $(PROJECT_TMPDIR)/check-build-prerequisites,$$^), \
	  $$(eval _sed_args += $$(shell $(_jq) -r '$$(JSON_OUTPUTS_TO_SED_ARGS_jq)' $$(_buildMetaJSON))))
	$$(if $$(_sed_args),$(_V_) $(_sed) -i $$(strip $$(_sed_args)) $$@.new)
	$(_V_) $(_mv) -f $$@.new $$@

  # Capture the output of the version command to a file as a Makefile target
  # so that it will run exactly once per target, and only if that target is
  # required for the build. Declare the target as .PHONY so that it will always
  # be rebuilt if required.
  .PHONY: $($(_pvarname)_versionCommandScript)
  $($(_pvarname)_versionCommandScript):
	-$(_rm) -f $$@
	$(_V_) $(_jq) -r --arg pname "$(_pname)" '$$(strip $$(JSON_VERSION_TO_COMMAND_jq))' $$(MANIFEST_LOCK) > $$@

  $($(_pvarname)_versionFile): $($(_pvarname)_versionCommandScript)
	-$(_rm) -f $$@
	$(_V_) source $$< > $$@

  # Insert mode-specific template.
  $(call BUILD_$(_build_mode)_template)

  # Recall that the $(_pvarname)_CHECK_RESULT_LINKS target as declared in the
  # COMMON_BUILD_VARS_template checks that the result symlinks point to the
  # expected store paths.

  # Perform post-build checks common to all build modes.
  .INTERMEDIATE: $(_pvarname)_CHECK_BUILD
  $(_pvarname)_CHECK_BUILD: $(_pvarname)_CHECK_RESULT_LINKS
	@# Take this opportunity to fail the build if we spot fatal errors in the
	@# build output. Recall that we force the Nix build to "succeed" in all
	@# cases so that we can persist the buildCache, so when errors do happen
	@# this is communicated by way of a $out that is 1) a file and 2) contains
	@# the string "flox build failed (caching build dir)".
	$(_VV_) if [ -f $($(_pvarname)_result) ] && $(_grep) -q "flox build failed (caching build dir)" $($(_pvarname)_result); then \
	  echo "ERROR: flox build failed (see $($(_pvarname)_result)-log)" 1>&2; \
	  $(_rm) -f $($(_pvarname)_result); \
	  exit 1; \
	fi
	@# Then use the 'validate-build' script to:
	@# 1. verify that the build only contains references to packages from
	@#    a) its own "build" environment and b) any extra NEF or manifest
	@#    build storepaths referenced in its build script (as tracked in
	@#    "_buildDeps" and passed with "-x <dep>")
	@# 2. scan output for path references not found within the "build"
	@#    environment that can occur when replacing the "developcopy"
	@#    environment at the conclusion of a manifest build
	@# Emits diagnostics to stderr and returns nonzero result upon failure.
	$(_V_) $$(_nix_cache_env)$(_libexec_dir)/validate-build \
	  --build-env $$($(_pvarname)_build_wrapper_env) \
	  --develop-env $(FLOX_ENV) \
	  --system $(NIX_SYSTEM) \
	  --pname $(_pname) \
	  $$(if $$($(_pvarname)_buildDeps),$$(foreach _dep,$$($(_pvarname)_buildDeps),-x $$(_dep))) \
	  $$(shell $(_readlink) $($(_pvarname)_result))

  # Create targets for cleaning up the result and log symlinks.
  $(eval $(call CLEAN_result_link_template,$($(_pvarname)_result)))
  $(eval $(call CLEAN_result_link_template,$($(_pvarname)_result)-log))

  # Create a helper target for referring to the package by its name rather
  # than the [real] result symlink we're looking to create. (UNUSED)
  .PHONY: build/$(_pname)
  build/$(_pname): $(_pvarname)_CHECK_BUILD
endef

# Glean various values from locked manifest as we call the template.

# Select the build mode based on the manifest's "sandbox" setting:
#
#   pure                 -> nix_sandbox : the build runs inside the real Nix
#                                          build sandbox (hermetic).
#   null|off|warn|enforce -> local       : the build runs in-situ; for warn and
#                                          enforce the "virtual sandbox"
#                                          (libsandbox via LD_PRELOAD /
#                                          DYLD_INSERT_LIBRARIES) is layered on
#                                          to flag or block out-of-closure file
#                                          access. See BUILD_local_template,
#                                          where _virtualSandbox = filter-out
#                                          null off,$(_sandbox) drives the
#                                          PRELOAD_VARS/FLOX_VIRTUAL_SANDBOX
#                                          wiring. (off/null leave it empty, so
#                                          the preload is not applied.)
#
# Only "pure" routes away from the local build; every other value (including an
# unrecognized one) builds locally, and libsandbox itself ignores any
# FLOX_VIRTUAL_SANDBOX value outside (off|warn|enforce|pure).
$(foreach build,$(MANIFEST_BUILDS), \
  $(eval _pname = $(notdir $(build))) \
  $(eval _sandbox = $(shell \
    $(_jq) -r '.manifest.build."$(_pname)".sandbox' $(MANIFEST_LOCK))) \
  $(eval _sandbox_allow = $(shell \
    $(_jq) -r '(.manifest.build."$(_pname)"."sandbox-allow" // []) | join(" ") | @sh' $(MANIFEST_LOCK))) \
  $(if $(filter pure,$(_sandbox)), \
    $(eval $(call MANIFEST_BUILD_template,nix_sandbox)), \
    $(eval $(call MANIFEST_BUILD_template,local))))


# The following template renders targets for the Nix expression build mode.
define NIX_EXPRESSION_BUILD_template =
  # We want to create build-specific variables, and variable names cannot
  # have "-" in them so we create a version of the build "pname" replacing
  # this with "_" for use in variable names.
  $(eval _pvarname = $(call mkVarname,$(_pname)))

  # Evaluate the build against the materialized builder lock, listed as the
  # first prerequisite so that make itself flags a missing lock in relation
  # to the target being evaluated, rather than leaving `nix eval` to report
  # the absent file without that context. The CLI passes an absolute,
  # temporary path. The eval must run each invocation
  # (the expressions the eval reads are not prerequisites make can see), so
  # the target is .PHONY: the recipe is triggered irrespective of the
  # eval.json file's presence or timestamp.
  .PHONY: $($(_pvarname)_evalJSON)
  $($(_pvarname)_evalJSON): $(CATALOG_LOCKFILE) $(PROJECT_TMPDIR)/check-build-prerequisites
	$(_V_) $(_mkdir) -p $$(@D)
	$(_V_) $$(_nix) eval -L --file $(_nef) \
	  --argstr nixpkgs-lib-url '$(NIXPKGS_LIB_URL)' \
	  --argstr nixpkgs-url '$(EXPRESSION_BUILD_NIXPKGS_URL)' \
	  --argstr system '$(NIX_SYSTEM)' \
	  --argstr source-ref '$(NIX_EXPRESSION_REF)' \
	  --argstr catalog-lockfile '$$(abspath $$<)' \
	  --json \
	  --apply 'pkg: { \
	    drvPath = pkg.drvPath; \
	    version = pkg.version or "unknown"; \
	    name = pkg.name; \
	    pname = pkg.pname or pkg.name; \
	    meta = pkg.meta or null; \
	  }' \
	  pkgs.$(_pname) > $$@

  # Project the eval into the {pname, system, name, version, drvPath} shape
  # consumed by the `eval` goal's EVAL_RESULT_FILE. `pname` keys the entry
  # to its package so callers evaluating several packages can tell the
  # results apart.
  $($(_pvarname)_evalResultJSON): $($(_pvarname)_evalJSON)
	$(_V_) $(_mkdir) -p $$(@D)
	$(_V_) $(_jq) --arg pname '$(_pname)' --arg system '$(NIX_SYSTEM)' \
	  '{ pname: $$$$pname, system: $$$$system, name, version, drvPath }' \
	  $$< > $$@

  # Following a successful eval, carry on with building the drvPath directly.
  $($(_pvarname)_buildJSON): $($(_pvarname)_evalJSON)
	@# Now that we have the metadata, set the _name.
	$$(eval _name = $$(shell $(_jq) -r '.name' $$<))
	$$(eval _drvPath = $$(shell $(_jq) -r '.drvPath' $$<))
	@# Verify that the drvPath still exists in the store because there
	@# is a very small but non-zero chance that the package has been
	@# garbage collected since the eval was performed.
	$$(if $$(wildcard $$(_drvPath)),,\
	  $$(error $$(_drvPath) has been garbage collected - please try again))
	@echo "Building $$(_name) in Nix expression mode"
	$(_V_) $$(_nix) build --json -L --out-link $($(_pvarname)_result) \
	  $$(_drvPath)'^*' > $$@

  # Recall that the $(_pvarname)_CHECK_RESULT_LINKS target as declared in the
  # COMMON_BUILD_VARS_template checks that the result symlinks point to the
  # expected store paths.

  # Perform post-build checks common to all build modes.
  .INTERMEDIATE: $(_pvarname)_CHECK_BUILD
  $(_pvarname)_CHECK_BUILD: $(_pvarname)_CHECK_RESULT_LINKS
	@# do something here?

  # Harvest the logfile from the build.
  $($(_pvarname)_logfile): $($(_pvarname)_buildJSON) $(_pvarname)_CHECK_BUILD
	$$(eval _drvPath = $$(shell $(_jq) -r '.[0].drvPath' $$<))
	$(_V_) ( $$(_nix) log $$(_drvPath) 2>/dev/null || echo "No logs available" ) > $($(_pvarname)_logfile)

  # Add the log to the store and create a GCRoot for it.
  $($(_pvarname)_result)-log: $($(_pvarname)_logfile)
	$(_V_) $$(_nix) build -L --out-link $($(_pvarname)_result)-log \
	  $$(shell $$(_nix) store add-file $($(_pvarname)_logfile))

  # Following a successful build, merge in the eval json. The catalog lock
  # is the CLI's concern: it created the lock this build consumed, so
  # nothing about it needs to travel back in the build results.
  $($(_pvarname)_buildMetaJSON): $($(_pvarname)_evalJSON) $($(_pvarname)_buildJSON) $($(_pvarname)_result)-log
	$(_V_) $(_jq) -n \
	  --arg system $(NIX_SYSTEM) \
	  --arg logfile $$(shell $(_readlink) $($(_pvarname)_result)-log) \
	  --argjson resultLinks '$$($(_pvarname)_resultLinks_json)' \
	  --slurpfile eval $($(_pvarname)_evalJSON) \
	  --slurpfile build $($(_pvarname)_buildJSON) \
	  '$$$$build[0][0] * $$$$eval[0] * { system:$$$$system, log:$$$$logfile, resultLinks:$$$$resultLinks }' > $$@
	@echo -e "Completed build of $$(_name) in Nix expression mode\n"

  # Create targets for cleaning up the result and log symlinks.
  $(eval $(call CLEAN_result_link_template,$($(_pvarname)_result)))
  $(eval $(call CLEAN_result_link_template,$($(_pvarname)_result)-log))

  # Create targets for cleaning up all other NEF output result symlinks.
  $(if $(wildcard $($(_pvarname)_buildJSON)), \
    $(eval _outputs = $(shell $(_jq) -r '.[0].outputs | keys[]' $($(_pvarname)_buildJSON))) \
    $(foreach _output,$(_outputs), \
      $(eval $(call CLEAN_result_link_template,$($(_pvarname)_result)-$(_output)))))

  # Create a helper target for referring to the package by its name rather
  # than the [real] result symlink we're looking to create. (UNUSED)
  .PHONY: build/$(_pname)
  build/$(_pname): $($(_pvarname)_buildMetaJSON)
endef

$(foreach _pname,$(NIX_EXPRESSION_BUILDS), \
  $(eval $(call NIX_EXPRESSION_BUILD_template)))

# Combine JSON build data for each build and write to BUILD_RESULT_FILE.
# The result file is a per-invocation temp file the CLI pre-creates, and it
# must be regenerated unconditionally: marking it .PHONY makes make trigger
# the recipe irrespective of the file's presence or timestamp, so the
# aggregation can never tie with prerequisites written in the same second.
.PHONY: $(BUILD_RESULT_FILE)
$(BUILD_RESULT_FILE): $(foreach pname,$(PACKAGES),$($(subst -,_,$(pname))_buildMetaJSON))
	$(_VV_) [ -n "$^" ] || ( echo "ERROR: PACKAGES not defined or empty" 1>&2; exit 1 )
	$(_VV_) $(_jq) -s . $^ > $@

# Finally, we create the "build" target to invoke the $(BUILD_RESULT_FILE)
# target which has the effect of building all requested $(PACKAGES).
.PHONY: build
build: $(BUILD_RESULT_FILE)

# Combine JSON eval data for each build and write to EVAL_RESULT_FILE. This
# mirrors BUILD_RESULT_FILE above — including the .PHONY marking of the
# per-invocation result file — but stops at the NEF eval targets and never
# invokes `nix build`. Unlike the `build` goal's GC-window check at
# $(_pvarname)_buildJSON above, no wildcard check on the drvPath is added
# here: the goal uses the drvPath for nothing, so there is no window inside
# make to protect. The caller of `eval` is the one who uses the drvPath
# afterward, and owns that window instead.
.PHONY: $(EVAL_RESULT_FILE)
$(EVAL_RESULT_FILE): $(foreach pname,$(PACKAGES),$($(subst -,_,$(pname))_evalResultJSON))
	$(_VV_) [ -n "$^" ] || ( echo "ERROR: PACKAGES not defined or empty" 1>&2; exit 1 )
	$(_VV_) $(_jq) -s . $^ > $@

# The "eval" target resolves all requested $(PACKAGES) to their store
# derivation paths, without building anything.
.PHONY: eval
eval: $(EVAL_RESULT_FILE)


# Add a target for cleaning up the build artifacts.
.PHONY: clean
clean: $(clean_targets)
