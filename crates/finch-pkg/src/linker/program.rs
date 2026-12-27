//! One program that a command keeps, and when the next command can use it again.
//! `finch build` and `finch test` share these rules.
//!
//! Three things lie in `deps` for a program: its object, a record and a lock. The
//! record names the sources, the object, the native inputs and the program that
//! belong together. A build that is stopped leaves a record that asks for the rest.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use finch_codegen::{LinkOptions, packed_symbols};
use finch_sema::PackageInput;
use finchc::NativeLibraries;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{BuildConfig, BuildError, ResolvedRustBinding, files, fingerprint};
use crate::packed::{self, Names, PackedFolder};
use crate::workspace::Workspace;

/// What a program is made of and where it goes.
pub(crate) struct Plan<'a> {
    /// The files in `deps` have this name. No other program of the profile has it.
    pub(crate) name: &'a str,
    pub(crate) output: PathBuf,
    pub(crate) input: &'a PackageInput,
    pub(crate) bindings: &'a [ResolvedRustBinding],
    /// From [`fingerprint::compute`].
    pub(crate) source_key: &'a str,
}

/// What the compiler made from a [`Plan`].
pub(crate) struct Compiled<T> {
    /// None if the sources are right and there is nothing to run.
    pub(crate) object: Option<Vec<u8>>,
    /// What the command has to know about the program, also when it is used again.
    pub(crate) about: T,
}

/// What a build says while it works.
pub(crate) enum Progress {
    Fresh,
    Linking,
    Compiling,
    /// Lines about the files of `[files]`.
    Packing(Vec<String>),
}

/// A finished program. Until this is dropped, no other command replaces it.
pub(crate) struct Built<T> {
    pub(crate) was_fresh: bool,
    pub(crate) has_program: bool,
    pub(crate) about: T,
    _lock: fs::File,
}

#[derive(Serialize, Deserialize)]
struct Record<T> {
    source_key: String,
    /// The hash of the object, or none if there is nothing to run.
    object: Option<String>,
    /// None until the object is linked.
    linked: Option<Linked>,
    packed: Names,
    about: T,
}

#[derive(PartialEq, Serialize, Deserialize)]
struct Linked {
    /// From [`fingerprint::binary`].
    inputs: String,
    /// From [`fingerprint::installed`].
    program: Option<String>,
}

struct Link {
    options: LinkOptions,
    inputs: String,
    packed: Vec<PackedFolder>,
}

/// What a program needs whose sources did not change.
enum Look {
    Nothing,
    Link(Link),
}

/// Builds the programs of one command, also several at the same time.
pub(crate) struct Programs<'a> {
    ws: &'a Workspace,
    config: &'a BuildConfig,
    deps_dir: PathBuf,
    native: Mutex<NativeLibraries>,
}

impl<'a> Programs<'a> {
    pub(crate) fn new(ws: &'a Workspace, config: &'a BuildConfig) -> Self {
        Self {
            ws,
            config,
            deps_dir: ws.target_dir.join(config.profile_dir_name()).join("deps"),
            native: Mutex::default(),
        }
    }

    pub(crate) fn deps_dir(&self) -> &Path {
        &self.deps_dir
    }

    /// The program of the last build if it can be used as it is. While another
    /// command builds it there is none.
    pub(crate) fn find<T: DeserializeOwned>(
        &self,
        plan: &Plan<'_>,
    ) -> Result<Option<Built<T>>, BuildError> {
        let Some(lock) = files::lock_to_look(&self.deps_dir, &lock_name(plan))? else {
            return Ok(None);
        };
        let record = files::read_record::<Record<T>>(&self.record_path(plan));
        let Some(record) = record.filter(|record| record.source_key == plan.source_key) else {
            return Ok(None);
        };
        Ok(match self.look(plan, &record)? {
            Look::Nothing => Some(Built {
                was_fresh: true,
                has_program: record.object.is_some(),
                about: record.about,
                _lock: lock,
            }),
            Look::Link(_) => None,
        })
    }

    /// Compare a record of the same sources with what is there now.
    fn look<T>(&self, plan: &Plan<'_>, record: &Record<T>) -> Result<Look, BuildError> {
        if record.object.is_none() {
            return Ok(Look::Nothing);
        }
        let packed = packed::pack(self.ws, plan.input, &record.packed.symbols())?;
        let ready = self.prepare_link(plan, packed)?;
        let now = Some(Linked {
            inputs: ready.inputs.clone(),
            program: fingerprint::installed(&plan.output),
        });
        let is_whole = plan.output.is_file() && self.object_path(plan).is_file();
        Ok(if is_whole && record.linked == now {
            Look::Nothing
        } else {
            Look::Link(ready)
        })
    }

    /// Use the program of the last build again, link its object again, or call
    /// `compile` and link what it returns.
    pub(crate) fn build<T: Serialize + DeserializeOwned>(
        &self,
        plan: &Plan<'_>,
        say: &dyn Fn(Progress),
        compile: impl FnOnce() -> Result<Compiled<T>, BuildError>,
    ) -> Result<Built<T>, BuildError> {
        let lock = files::lock(&self.deps_dir, &lock_name(plan))?;
        let built = |was_fresh, has_program, about| Built {
            was_fresh,
            has_program,
            about,
            _lock: lock,
        };
        let record_path = self.record_path(plan);
        let before = files::read_record::<Record<T>>(&record_path);
        // What was packed before is not new, also after an edit of the sources.
        let (before, packed_before) = match before {
            Some(record) if record.source_key == plan.source_key => (Some(record), None),
            other => (None, other.map(|record| record.packed)),
        };

        // Validate native archives on a possible hit. On a cold build, report
        // Finch diagnostics before invoking Cargo or looking for a runtime.
        let mut link = None;
        let mut kept = None;
        let packed_before = match before {
            None => packed_before.unwrap_or_default(),
            Some(record) => {
                match self.look(plan, &record)? {
                    Look::Nothing => {
                        say(Progress::Fresh);
                        return Ok(built(true, record.object.is_some(), record.about));
                    }
                    Look::Link(ready) => link = Some(ready),
                }
                kept = fs::read(self.object_path(plan))
                    .ok()
                    .filter(|bytes| record.object == Some(fingerprint::object(bytes)))
                    .map(|object| (object, record.about));
                record.packed
            }
        };

        let (object, about) = match kept {
            Some(kept) => {
                say(Progress::Linking);
                kept
            }
            None => {
                say(Progress::Compiling);
                let compiled = compile()?;
                let Some(object) = compiled.object else {
                    let record = Record {
                        source_key: plan.source_key.to_owned(),
                        object: None,
                        linked: None,
                        packed: packed_before,
                        about: compiled.about,
                    };
                    files::write_record(&record_path, &record)?;
                    return Ok(built(false, false, record.about));
                };
                (object, compiled.about)
            }
        };
        let link = match link {
            Some(link) => link,
            None => {
                let used = packed_symbols(&object)?;
                self.prepare_link(plan, packed::pack(self.ws, plan.input, &used)?)?
            }
        };
        say(Progress::Packing(packed_before.describe(&link.packed)));

        // The old record must be gone before the first new file is there.
        let mut record = Record {
            source_key: plan.source_key.to_owned(),
            object: Some(fingerprint::object(&object)),
            linked: None,
            packed: Names::new(&link.packed),
            about,
        };
        files::write_record(&record_path, &record)?;
        finchc::driver::link(&packed::objects(&object, &link.packed), &link.options)?;
        record.linked = Some(Linked {
            inputs: link.inputs,
            program: fingerprint::installed(&plan.output),
        });
        files::write_record(&record_path, &record)?;
        Ok(built(false, true, record.about))
    }

    fn record_path(&self, plan: &Plan<'_>) -> PathBuf {
        self.deps_dir.join(format!("{}.program.json", plan.name))
    }

    fn object_path(&self, plan: &Plan<'_>) -> PathBuf {
        self.deps_dir.join(format!("{}.finch.o", plan.name))
    }

    fn prepare_link(&self, plan: &Plan<'_>, packed: Vec<PackedFolder>) -> Result<Link, BuildError> {
        // Cargo builds a library once. Whoever comes second needs the same one.
        let mut native = self.native.lock().unwrap_or_else(PoisonError::into_inner);
        let options = native.link_options(
            self.ws.target,
            self.config.release,
            self.config.runtime_lib.as_deref(),
            &self.ws.cache_dir,
            &plan.output,
            plan.bindings,
        )?;
        drop(native);
        let inputs = fingerprint::binary(&options, &packed)?;
        Ok(Link {
            // The debugger on macOS reads this file. Everywhere, a build that finds
            // only native code changed links it again.
            options: options.with_keep_object(self.object_path(plan)),
            inputs,
            packed,
        })
    }
}

/// Two packages can have a program of the same name at the same place.
fn lock_name(plan: &Plan<'_>) -> String {
    let place = plan.output.file_name().unwrap_or_default();
    format!("{}.program", place.to_string_lossy())
}
