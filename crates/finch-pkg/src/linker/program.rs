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
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{BuildConfig, BuildError, NativeLibraries, ResolvedRustBinding, files, fingerprint};
use crate::packed::{self, Names, PackedFolder};
use crate::workspace::Workspace;

/// What a program is made of and where it goes.
pub(crate) struct Plan {
    /// The files in `deps` have this name. No other program of the profile has it.
    pub(crate) name: String,
    pub(crate) output: PathBuf,
    pub(crate) input: PackageInput,
    pub(crate) bindings: Vec<ResolvedRustBinding>,
    /// From [`fingerprint::compute`].
    pub(crate) source_key: String,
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

    /// Use the program of the last build again, link its object again, or call
    /// `compile` and link what it returns.
    pub(crate) fn build<T: Serialize + DeserializeOwned>(
        &self,
        plan: &Plan,
        say: &dyn Fn(Progress),
        compile: impl FnOnce() -> Result<Compiled<T>, BuildError>,
    ) -> Result<Built<T>, BuildError> {
        // Two packages can have a program of the same name at the same place.
        let place = plan.output.file_name().unwrap_or_default();
        let lock = files::lock(
            &self.deps_dir,
            &format!("{}.program", place.to_string_lossy()),
        )?;
        let built = |was_fresh, has_program, about| Built {
            was_fresh,
            has_program,
            about,
            _lock: lock,
        };
        let record_path = self.deps_dir.join(format!("{}.program.json", plan.name));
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
                let Some(object) = &record.object else {
                    say(Progress::Fresh);
                    return Ok(built(true, false, record.about));
                };
                let packed = packed::pack(self.ws, &plan.input, &record.packed.symbols())?;
                let ready = self.prepare_link(plan, packed)?;
                let now = Some(Linked {
                    inputs: ready.inputs.clone(),
                    program: fingerprint::installed(&plan.output),
                });
                let kept_object = self.object_path(plan);
                if record.linked == now && plan.output.is_file() && kept_object.is_file() {
                    say(Progress::Fresh);
                    return Ok(built(true, true, record.about));
                }
                link = Some(ready);
                kept = fs::read(kept_object)
                    .ok()
                    .filter(|bytes| fingerprint::object(bytes) == *object)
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
                        source_key: plan.source_key.clone(),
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
                self.prepare_link(plan, packed::pack(self.ws, &plan.input, &used)?)?
            }
        };
        say(Progress::Packing(packed_before.describe(&link.packed)));

        // The old record must be gone before the first new file is there.
        let mut record = Record {
            source_key: plan.source_key.clone(),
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

    fn object_path(&self, plan: &Plan) -> PathBuf {
        self.deps_dir.join(format!("{}.finch.o", plan.name))
    }

    fn prepare_link(&self, plan: &Plan, packed: Vec<PackedFolder>) -> Result<Link, BuildError> {
        // Cargo builds a library once. Whoever comes second needs the same one.
        let mut native = self.native.lock().unwrap_or_else(PoisonError::into_inner);
        let options = native.link_options(self.ws, self.config, &plan.output, &plan.bindings)?;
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
