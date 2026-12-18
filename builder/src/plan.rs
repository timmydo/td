//! A single-threaded build-plan coordinator. Only cold realizations
//! overlap. Cache admission, dependency substitution and STEP publication
//! stay here, with one shared closure memo and persistent index.

use crate::{check_memory, lock, sys, OutputReg};
use std::io::Write;
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::time::Instant;
use td_engine::allocation::{self, Alloc};

pub struct Step {
    pub name: String,
    pub recipe: String,
    pub scratch: PathBuf,
    pub source_key: String,
    pub ancestors: Vec<usize>,
    pub entries: Vec<lock::Entry>,
    state: State,
}

enum State {
    Pending,
    Running {
        worker: Child,
        jobs: usize,
        path: String,
        started: Instant,
    },
    Done(String),
}

impl Step {
    pub fn output(&self) -> Option<&str> {
        match &self.state {
            State::Done(path) => Some(path),
            _ => None,
        }
    }

    fn ready(&self, steps: &[Step]) -> bool {
        matches!(self.state, State::Pending)
            && self
                .ancestors
                .iter()
                .all(|&i| steps.get(i).is_some_and(|step| step.output().is_some()))
    }
}

fn dependencies(entries: &[lock::Entry]) -> impl Iterator<Item = &str> {
    entries
        .iter()
        .filter(|e| e.class == lock::Class::TdRecipeOutput)
        .map(|e| e.name.as_str())
}

pub fn output<'a>(steps: &'a [Step], name: &str) -> Option<&'a str> {
    steps.iter().find(|s| s.name == name)?.output()
}

pub fn add(
    steps: &mut Vec<Step>,
    name: &str,
    recipe: String,
    entries: Vec<lock::Entry>,
    scratch: PathBuf,
    source_key: String,
) -> Result<(), String> {
    let admission = Alloc::UNLIMITED;
    // A step owns scratch/<name> exclusively, including on a cache hit.
    if matches!(name, "" | "." | ".." | "tdstore")
        || name.contains('/')
        || steps.iter().any(|s| s.name == name)
    {
        return Err("duplicate or invalid build-plan step name".into());
    }
    // Keep provenance independent of completion order. Only this
    // step's transitive producers can supply recipe-output databases.
    let mut included = allocation::filled_vec(&admission, steps.len(), false)
        .map_err(|_| "dependency map allocation failed")?;
    for dep in dependencies(&entries) {
        let Some((index, producer)) = steps.iter().enumerate().find(|(_, s)| s.name == dep) else {
            return Err(allocation::format_in(&admission, format_args!(
                "step `{name}': lock entry `{dep}' is td-recipe-output but no earlier step built it (plan out of topo order?)"
            )).unwrap_or_default());
        };
        for i in std::iter::once(index).chain(producer.ancestors.iter().copied()) {
            *included.get_mut(i).ok_or("invalid dependency index")? = true;
        }
    }
    let mut ancestors = Vec::new();
    for (i, _) in included
        .into_iter()
        .enumerate()
        .filter(|(_, include)| *include)
    {
        allocation::push_in(&admission, &mut ancestors, i)
            .map_err(|_| "dependency list allocation failed")?;
    }
    let name =
        allocation::string_in(&admission, name).map_err(|_| "step name allocation failed")?;
    allocation::push_in(
        &admission,
        steps,
        Step {
            name,
            recipe,
            scratch,
            source_key,
            ancestors,
            entries,
            state: State::Pending,
        },
    )
    .map_err(|_| "build plan allocation failed".into())
}

pub struct Child {
    pid: i64,
    diagnostic: UnixDatagram,
}

impl Child {
    fn failure(&self, name: &str, status: i32) -> String {
        let admission = Alloc::UNLIMITED;
        let mut buf = [0; 4096];
        let detail = self
            .diagnostic
            .recv(&mut buf)
            .ok()
            .and_then(|n| buf.get(..n))
            .and_then(|s| std::str::from_utf8(s).ok())
            .unwrap_or("worker did not report a diagnostic");
        let exit = std::process::ExitStatus::from_raw(status);
        allocation::format_in(
            &admission,
            format_args!("build-plan step `{name}' failed ({exit}): {detail}"),
        )
        .unwrap_or_default()
    }
}

pub enum Build {
    Ready(Vec<OutputReg>),
    Running { worker: Child, path: String },
}

pub struct Worker<'a> {
    pub name: &'a str,
    pub store: &'a Path,
    pub jobs: usize,
}

impl Worker<'_> {
    // Only the standalone, single-threaded build-plan process forks.
    // The worker inherits the authenticated inputs and the miss's flock.
    // The coordinator drops its copy before starting another step.
    pub fn start(
        self,
        path: String,
        scratch: &Path,
        realize: impl FnOnce() -> Result<Vec<OutputReg>, String>,
    ) -> Result<Build, String> {
        let parent = i64::from(std::process::id());
        let mut tasks = std::fs::read_dir("/proc/self/task")
            .map_err(|_| "cannot check build-plan thread count")?;
        if !matches!(tasks.next(), Some(Ok(_))) || tasks.next().is_some() {
            return Err("build-plan workers require a single-threaded coordinator".into());
        }
        drop(tasks);
        // Relay one bounded diagnostic so the original failure survives
        // a sibling's log traffic while the coordinator drains the plan.
        let (diagnostic, sender) =
            UnixDatagram::pair().map_err(|_| "open worker diagnostic socket")?;
        diagnostic
            .set_nonblocking(true)
            .and_then(|_| sender.set_nonblocking(true))
            .map_err(|_| "configure worker diagnostic socket")?;
        let pid = sys::fork().map_err(|_| "fork build-plan worker failed")?;
        if pid != 0 {
            return Ok(Build::Running {
                worker: Child { pid, diagnostic },
                path,
            });
        }
        if sys::set_pdeathsig(sys::SIGKILL).is_err() || sys::getppid() != parent {
            sys::exit_group(1);
        }
        let result = (|| {
            let mut buf = [0; 32];
            let bytes = (self.jobs as u64).saturating_mul(check_memory::BUILD_JOB_TOKEN_BYTES);
            let budget = allocation::format_into(&mut buf, format_args!("{bytes}"))
                .map_err(|_| "invalid worker budget")?;
            std::env::set_var(check_memory::JOB_BUDGET_ENV, budget);
            eprintln!(
                "td-builder: build-plan step `{}': {} compiler job(s)",
                self.name, self.jobs
            );
            let regs = realize()?;
            let actual = crate::stage_plan_output(self.name, scratch, self.store, regs)?;
            if actual != path {
                return Err("realized output differs from planned output".into());
            }
            Ok::<_, String>(())
        })();
        if let Err(error) = result {
            let _ = sender.send(
                error
                    .as_bytes()
                    .get(..error.floor_char_boundary(4096))
                    .unwrap_or_default(),
            );
            eprintln!("td-builder: build-plan step `{}': {error}", self.name);
            sys::exit_group(1);
        }
        sys::exit_group(0);
    }
}

fn next(steps: &[Step], total: usize) -> Option<(usize, usize)> {
    let mut free = total;
    for step in steps {
        if let State::Running { jobs, .. } = step.state {
            free = free.checked_sub(jobs)?;
        }
    }
    if free == 0 {
        return None;
    }
    // Don't strand the long kernel make at a fraction of its normal -j.
    if let Some(index) = steps
        .iter()
        .position(|s| s.name == "linux-x86-64" && s.ready(steps))
    {
        return (free == total).then_some((index, total));
    }
    let mut ready = steps.iter().enumerate().filter(|(_, s)| s.ready(steps));
    let (index, _) = ready.next()?;
    let count = 1 + ready.take(free - 1).count();
    // Leave two compiler jobs per busy recipe where possible.
    let width = count.min((free / 2).max(2));
    Some((index, free.div_ceil(width)))
}

fn publish(step: &mut Step, path: String, started: Instant, store: &Path) -> Result<(), String> {
    if crate::timing_on() {
        eprintln!(
            "[timing] step {} {}ms",
            step.name,
            started.elapsed().as_millis()
        );
    }
    let admission = Alloc::UNLIMITED;
    // A concurrent tool can have left stdout mid-line.
    let line = allocation::format_in(&admission, format_args!("\nSTEP {} {path}\n", step.name))
        .map_err(|_| "could not format committed build-plan output")?;
    std::io::stdout()
        .lock()
        .write_all(line.as_bytes())
        .map_err(|_| "could not publish committed build-plan output")?;
    eprintln!(
        "td-builder: build-plan step `{}': out {path} (staged into td-store {})",
        step.name,
        store.display()
    );
    step.state = State::Done(path);

    Ok(())
}

fn complete(steps: &mut [Step], pid: i64, status: i32, store: &Path) -> Result<(), String> {
    let step = steps
        .iter_mut()
        .find(|s| matches!(&s.state, State::Running {worker, ..} if worker.pid == pid))
        .ok_or("unexpected build-plan worker")?;
    let State::Running {
        worker,
        path,
        started,
        ..
    } = std::mem::replace(&mut step.state, State::Pending)
    else {
        return Err("missing build-plan worker".into());
    };
    if status != 0 {
        return Err(worker.failure(&step.name, status));
    }
    publish(step, path, started, store)
}

pub fn run(
    steps: &mut [Step],
    total: usize,
    mut start: impl FnMut(&Step, &[Step], Option<usize>) -> Result<Build, String>,
    store: &Path,
    mut wait: impl FnMut() -> std::io::Result<(i64, i32)>,
) -> Result<(), String> {
    let mut launch = |steps: &mut [Step], index: usize, jobs: usize| -> Result<(), String> {
        let (prior, tail) = steps
            .split_at_mut_checked(index)
            .ok_or("invalid plan index")?;
        let step = tail.first_mut().ok_or("missing plan step")?;
        let started = Instant::now();
        match start(step, prior, (jobs < total).then_some(jobs))? {
            Build::Running { worker, path } => {
                step.state = State::Running {
                    worker,
                    jobs,
                    path,
                    started,
                };
                Ok(())
            }
            Build::Ready(regs) => {
                let path = crate::stage_plan_output(&step.name, &step.scratch, store, regs)?;
                publish(step, path, started, store)
            }
        }
    };
    // After a failure, admit nothing new but still publish successful
    // siblings. Each STEP roots that committed output for a retry.
    let mut result = Ok(());
    loop {
        if result.is_ok() {
            if let Some((index, jobs)) = next(steps, total) {
                result = launch(steps, index, jobs);
                continue;
            }
        }
        if !steps
            .iter()
            .any(|s| matches!(s.state, State::Running { .. }))
        {
            result?;
            return if steps.iter().all(|s| s.output().is_some()) {
                Ok(())
            } else {
                Err("build plan stalled with no ready step".into())
            };
        }
        match wait() {
            Ok((pid, status)) => result = result.and(complete(steps, pid, status, store)),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                // Keep the cache lease until even an unreported worker is gone.
                for step in steps {
                    if let State::Running { worker, .. } = &step.state {
                        while let Err(error) = sys::waitpid(worker.pid) {
                            if error.kind() != std::io::ErrorKind::Interrupted {
                                break;
                            }
                        }
                    }
                }
                return result.and(Err("wait for build-plan worker failed".into()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn child(pid: i64) -> Child {
        let (diagnostic, sender) = UnixDatagram::pair().unwrap();
        diagnostic.set_nonblocking(true).unwrap();
        sender.send(b"fixture compiler failed").unwrap();
        Child { pid, diagnostic }
    }

    fn push(steps: &mut Vec<Step>, name: &str, deps: &[&str]) {
        let entries = deps
            .iter()
            .map(|dep| lock::Entry {
                name: dep.to_string(),
                path: "pending".into(),
                class: lock::Class::TdRecipeOutput,
            })
            .collect();
        add(
            steps,
            name,
            String::new(),
            entries,
            PathBuf::new(),
            String::new(),
        )
        .unwrap();
    }

    #[test]
    fn completion_releases_jobs_and_only_unblocks_its_consumers() {
        let mut steps = Vec::new();
        push(&mut steps, "base", &[]);
        push(&mut steps, "left", &["base"]);
        push(&mut steps, "right", &["base"]);
        push(&mut steps, "next", &["right"]);
        push(&mut steps, "join", &["left", "next"]);
        assert_eq!(steps[3].ancestors, [0, 2]);
        assert_eq!(steps[4].ancestors, [0, 1, 2, 3]);
        steps[0].state = State::Done("base".into());
        let mut launches = Vec::new();
        let mut exits = [2, 3, 1].into_iter();
        let error = run(
            &mut steps,
            9,
            |step, prior, jobs| {
                launches.push((step.name.clone(), jobs));
                if step.name == "join" {
                    assert_eq!(output(prior, "next"), Some("next"));
                    assert_eq!(output(prior, "left"), Some("left"));
                    return Err("stop before real build".into());
                }
                if step.name == "next" {
                    assert_eq!(output(prior, "left"), None);
                    assert_eq!(output(prior, "right"), Some("right"));
                }
                Ok(Build::Running {
                    worker: child(launches.len() as i64),
                    path: step.name.clone(),
                })
            },
            Path::new("store"),
            || Ok((exits.next().unwrap(), 0)),
        )
        .unwrap_err();
        assert_eq!(error, "stop before real build");
        assert_eq!(
            launches,
            [
                ("left".into(), Some(5)),
                ("right".into(), Some(4)),
                ("next".into(), Some(4)),
                ("join".into(), None),
            ]
        );
    }

    #[test]
    fn failed_worker_cannot_publish_or_unlock_its_consumer() {
        for status in [9, 256] {
            let mut steps = Vec::new();
            push(&mut steps, "producer", &[]);
            push(&mut steps, "consumer", &["producer"]);
            push(&mut steps, "independent", &[]);
            let mut starts = 0;
            let mut exits = [(1, status), (2, 0)].into_iter();
            let error = run(
                &mut steps,
                2,
                |step, _, jobs| {
                    assert_ne!(step.name, "consumer");
                    assert_eq!(jobs, Some(1));
                    starts += 1;
                    Ok(Build::Running {
                        worker: child(starts),
                        path: step.name.clone(),
                    })
                },
                Path::new("store"),
                || Ok(exits.next().unwrap()),
            )
            .unwrap_err();
            assert_eq!(starts, 2);
            assert!(error.contains("producer"));
            assert!(error.contains("fixture compiler failed"));
            assert!(steps[0].output().is_none());
            assert!(steps[1].output().is_none());
            assert_eq!(steps[2].output(), Some("independent"));
        }
    }

    #[test]
    fn small_grants_and_the_kernel_keep_all_available_jobs() {
        let mut steps = Vec::new();
        push(&mut steps, "a", &[]);
        push(&mut steps, "b", &[]);
        assert_eq!(next(&steps, 1), Some((0, 1)));
        assert_eq!(next(&steps, 2), Some((0, 1)));
        push(&mut steps, "linux-x86-64", &[]);
        assert_eq!(next(&steps, 10), Some((2, 10)));
        steps[0].state = State::Running {
            worker: child(1),
            path: String::new(),
            jobs: 2,
            started: Instant::now(),
        };
        assert_eq!(next(&steps, 10), None);
    }

    #[test]
    fn step_scratch_is_exclusive() {
        let mut steps = Vec::new();
        push(&mut steps, "first", &[]);
        for name in ["first", "tdstore", "..", "/x", "a/b"] {
            assert!(add(
                &mut steps,
                name,
                String::new(),
                Vec::new(),
                PathBuf::new(),
                String::new()
            )
            .is_err());
        }
    }
}
