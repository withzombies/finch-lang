//! A system lookup cannot be stopped, so a dead name server holds its thread
//! for many seconds. Callers that ask for the same name share one lookup, and
//! a name that answered promptly the last time has threads of its own.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::ResolveError;
use crate::io::deadline::{Deadline, check, park};
use crate::sched::blocking_pool::{BlockingJobHandle, BlockingPool};

type Found = Result<Vec<SocketAddr>, ResolveError>;
type Caller = Arc<BlockingJobHandle<Found>>;

const PROMPT: Duration = Duration::from_secs(1);
const MOST_PROMPT_NAMES: usize = 1024;

struct Lookup {
    key: Arc<()>,
    is_prompt: bool,
    job: Option<Arc<BlockingJobHandle<()>>>,
    callers: Vec<Caller>,
}

#[derive(Default)]
struct Names {
    running: HashMap<String, Lookup>,
    prompt: HashSet<String>,
}

fn lock(names: &Mutex<Names>) -> MutexGuard<'_, Names> {
    names.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) struct SharedLookups {
    names: Arc<Mutex<Names>>,
    pub(crate) any: BlockingPool,
    pub(crate) prompt: BlockingPool,
}

impl SharedLookups {
    /// A waiting name has at least one caller, so the callers bound both queues.
    pub(crate) fn new(any: usize, prompt: usize) -> Self {
        Self {
            names: Arc::default(),
            any: BlockingPool::new(any, usize::MAX),
            prompt: BlockingPool::new(prompt, usize::MAX),
        }
    }

    fn pool(&self, is_prompt: bool) -> &BlockingPool {
        if is_prompt { &self.prompt } else { &self.any }
    }

    /// How many tasks wait for the lookup of `host`.
    #[cfg(test)]
    pub(crate) fn callers(&self, host: &str) -> usize {
        let names = lock(&self.names);
        names.running.get(host).map_or(0, |all| all.callers.len())
    }

    pub(crate) fn resolve(
        &self,
        host: &str,
        deadline: Deadline,
        resolve: impl FnOnce(String) -> Found + Send + 'static,
    ) -> Found {
        deadline.remaining()?;
        let own = BlockingJobHandle::new(None);
        self.join(host, &own, resolve);
        let error = loop {
            if let Some(found) = own.try_take_completion() {
                return found.unwrap_or(Err(ResolveError::ResolverFailure(libc::EIO)));
            }
            let waited =
                check(Some(deadline)).and_then(|()| park(Some(deadline), &[], Some(&*own), None));
            if let Err(error) = waited {
                break error;
            }
        };
        self.leave(host, &own);
        // An answer that arrived in the meantime counts.
        own.try_take_completion()
            .flatten()
            .unwrap_or(Err(error.into()))
    }

    fn join(
        &self,
        host: &str,
        own: &Caller,
        resolve: impl FnOnce(String) -> Found + Send + 'static,
    ) {
        let key = Arc::new(());
        let is_prompt = {
            let mut names = lock(&self.names);
            if let Some(lookup) = names.running.get_mut(host) {
                lookup.callers.push(Arc::clone(own));
                return;
            }
            let is_prompt = names.prompt.contains(host);
            let lookup = Lookup {
                key: Arc::clone(&key),
                is_prompt,
                job: None,
                callers: vec![Arc::clone(own)],
            };
            names.running.insert(host.to_owned(), lookup);
            is_prompt
        };
        let mut run = Run {
            names: Arc::clone(&self.names),
            host: host.to_owned(),
            key: Arc::clone(&key),
            found: None,
        };
        // Dropping `run` takes the lock, also if the pool refuses the job.
        let job = self.pool(is_prompt).submit_revocable(move || {
            run.with(resolve);
        });
        if let Ok(job) = job
            && let Some(lookup) = lock(&self.names).running.get_mut(host)
            && Arc::ptr_eq(&lookup.key, &key)
        {
            lookup.job = Some(job);
        }
    }

    /// The last caller takes a waiting lookup along. One that runs stays, and a
    /// later caller of the same name joins it.
    fn leave(&self, host: &str, own: &Caller) {
        let cancelled = {
            let mut names = lock(&self.names);
            let Some(lookup) = names.running.get_mut(host) else {
                return;
            };
            lookup.callers.retain(|caller| !Arc::ptr_eq(caller, own));
            let alone = lookup.callers.is_empty();
            // Decide under the lock, so that nobody joins a cancelled lookup.
            match lookup
                .job
                .take_if(|job| alone && job.try_cancel_before_start())
            {
                Some(job) => {
                    let is_prompt = lookup.is_prompt;
                    names.running.remove(host);
                    Some((job, is_prompt))
                }
                None => None,
            }
        };
        if let Some((job, is_prompt)) = cancelled {
            self.pool(is_prompt).remove_cancelled(&job);
        }
    }
}

/// Hands the result to every caller, whichever way the job ends.
struct Run {
    names: Arc<Mutex<Names>>,
    host: String,
    key: Arc<()>,
    found: Option<(Found, Duration)>,
}

impl Run {
    fn with(&mut self, resolve: impl FnOnce(String) -> Found) {
        let start = Instant::now();
        let found = resolve(self.host.clone());
        self.found = Some((found, start.elapsed()));
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let found = self.found.take();
        let callers = {
            let mut names = lock(&self.names);
            match &found {
                Some((Ok(_), time)) if *time < PROMPT => {
                    if names.prompt.len() >= MOST_PROMPT_NAMES {
                        names.prompt.clear();
                    }
                    names.prompt.insert(self.host.clone());
                }
                Some(_) => _ = names.prompt.remove(&self.host),
                None => {}
            }
            let ours = names
                .running
                .get(&self.host)
                .is_some_and(|lookup| Arc::ptr_eq(&lookup.key, &self.key));
            if ours {
                names.running.remove(&self.host)
            } else {
                None
            }
        };
        for caller in callers.into_iter().flat_map(|lookup| lookup.callers) {
            caller.finish(found.as_ref().map(|(found, _)| found.clone()));
        }
    }
}
