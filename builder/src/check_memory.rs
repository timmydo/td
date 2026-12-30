//! Rootless memory scheduling shared by one user's hosted checks.
//!
//! The per-user host creates a fixed set of 1 GiB token files. Hosted check
//! requests and heavy gates hold exclusive locks on
//! those same files while they run. Kernel release of `flock` on process death
//! makes grants crash-safe without a privileged coordinator or caller knobs.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use td_engine::allocation;

use crate::run_capped::meminfo_value_bytes;

/// The CPUs this process may run on, 1 when the count cannot be read: what a
/// job budget is divided over. Engine-side, since a build's hosted job count
/// is one caller (see `engine_set`); the gate runner is the other.
pub(crate) fn nproc() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

pub const GIB: u64 = 1024 * 1024 * 1024;
// One-GiB admission granularity lets a finite per-user/container envelope run
// one serialized low-memory gate without weakening the 2-GiB-per-compiler-job
// rule below. Larger hosts receive the same byte grants as before.
pub const TOKEN_BYTES: u64 = GIB;
pub const BUILD_JOB_TOKEN_BYTES: u64 = 2 * GIB;

pub const HOST_CHILD_ENV: &str = "TD_CHECK_HOST_CHILD";
pub const HOST_RUNTIME_ENV: &str = "TD_CHECK_HOST_RUNTIME";
pub const TOKEN_DIR_ENV: &str = "TD_CHECK_HOST_TOKEN_DIR";
pub const TOKEN_COUNT_ENV: &str = "TD_CHECK_HOST_TOKEN_COUNT";
pub const BASE_TOKENS_ENV: &str = "TD_CHECK_HOST_BASE_TOKENS";
pub const GATE_TOKENS_ENV: &str = "TD_CHECK_HOST_GATE_TOKENS";
pub const RESERVE_BYTES_ENV: &str = "TD_CHECK_HOST_RESERVE_BYTES";
pub const JOB_BUDGET_ENV: &str = "TD_CHECK_JOB_BUDGET_BYTES";
/// The file a gate body publishes the bytes it holds beyond its own grant
/// in (`borrow_permit`); gate-run's tree watchdog adds them to the gate's
/// budget. A body without it borrows nothing.
pub const BORROWED_BYTES_FILE_ENV: &str = "TD_GATE_BORROWED_BYTES_FILE";

const MIN_RESERVE_BYTES: u64 = 2 * GIB;
const MEMORY_PSI_LIMIT: f64 = 10.0;
const ADMISSION_LOCK: &str = "admission.lock";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostBudget {
    pub work_bytes: u64,
    pub reserve_bytes: u64,
    pub token_count: usize,
    pub base_tokens: usize,
    pub gate_tokens: usize,
}

fn physical_memory() -> Result<u64, String> {
    meminfo_value_bytes("MemTotal:")
        .ok_or_else(|| "cannot read MemTotal from /proc/meminfo".to_string())
}

impl HostBudget {
    pub fn discover() -> Result<Self, String> {
        // Hosted commands are children of this coordinator, so its finite
        // ancestors are the execution envelope that matters. A submitting
        // shell's separate cgroup is deliberately not an authorization
        // boundary in this cooperative rootless design.
        let physical = physical_memory()?;
        let mut finite_headrooms = Vec::new();
        if let Some(nodes) = current_cgroup_ancestors() {
            for node in nodes {
                if let Some(limit) = read_limit(&node.join("memory.max"))? {
                    let current = read_number(&node.join("memory.current")).ok_or_else(|| {
                        format!("cannot read {}", node.join("memory.current").display())
                    })?;
                    finite_headrooms.push(limit.saturating_sub(current));
                }
            }
        }
        for node in v1_memory_cgroup_ancestors()? {
            let limit_path = node.join("memory.limit_in_bytes");
            let current_path = node.join("memory.usage_in_bytes");
            let limit = read_required_number(&limit_path)?;
            let current = read_required_number(&current_path)?;
            finite_headrooms.push(limit.saturating_sub(current));
        }
        Self::from_observed(physical, &finite_headrooms)
    }

    /// `pub(crate)` so a check-host test can assert that the budget it
    /// injects is one this arithmetic would actually produce.
    pub(crate) fn from_observed(physical: u64, finite_headrooms: &[u64]) -> Result<Self, String> {
        let reserve_bytes = (physical / 4).max(MIN_RESERVE_BYTES);
        let mut work_bytes = physical.saturating_sub(reserve_bytes);
        // The physical-MemAvailable arm already preserves the full host
        // reserve. A nested finite envelope needs its own fixed emergency
        // margin, not a second proportional subtraction from the same work.
        let ancestor_reserve = MIN_RESERVE_BYTES;
        for headroom in finite_headrooms {
            work_bytes = work_bytes.min(headroom.saturating_sub(ancestor_reserve));
        }
        let token_count = usize::try_from(work_bytes / TOKEN_BYTES)
            .map_err(|_| "memory token count does not fit this host")?;
        if token_count < 3 {
            return Err(format!(
                "only {} MiB is available after the host reserve; hosted checks need at least three 1 GiB memory tokens",
                work_bytes / (1024 * 1024)
            ));
        }
        // Preserve the established byte grants above 6/12 GiB while allowing
        // a 3-GiB envelope to serialize one 2-GiB gate behind a 1-GiB host
        // control-plane grant.
        let base_tokens = if token_count >= 12 {
            4
        } else if token_count >= 6 {
            2
        } else {
            1
        };
        let gate_tokens = 8.min(token_count.saturating_sub(base_tokens)).max(2);
        Ok(Self {
            work_bytes: work_bytes / TOKEN_BYTES * TOKEN_BYTES,
            reserve_bytes,
            token_count,
            base_tokens,
            gate_tokens,
        })
    }
}

#[derive(Debug)]
pub struct MemoryPermit {
    _files: Vec<File>,
    bytes: u64,
}

impl MemoryPermit {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

#[derive(Clone)]
pub struct TokenPool {
    dir: PathBuf,
    count: usize,
    reserve_bytes: u64,
    /// What the host lends now beyond a reserve (`lendable_bytes`).
    lendable: fn(u64) -> u64,
}

impl TokenPool {
    pub fn directory(&self) -> &Path {
        &self.dir
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// Older v2 clients reject larger counts. Admit their base against the
    /// same prefix they can lock so it leaves space for their first gate.
    pub fn legacy_view(mut self) -> Self {
        self.count = self.count.min(64);
        self
    }

    pub fn create(dir: &Path, budget: &HostBudget) -> Result<Self, String> {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("create memory-token directory {}: {e}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("protect memory-token directory {}: {e}", dir.display()))?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(dir.join(ADMISSION_LOCK))
            .map_err(|e| format!("create memory-token admission lock: {e}"))?;
        for i in 0..budget.token_count {
            let path = dir.join(format!("token-{i}"));
            OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&path)
                .map_err(|e| format!("create memory token {}: {e}", path.display()))?;
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            count: budget.token_count,
            reserve_bytes: budget.reserve_bytes,
            // A test holds who gets the tokens, not whether the tests
            // beside it leave this host memory to back them.
            lendable: match cfg!(test) {
                true => |_| u64::MAX,
                false => lendable_bytes,
            },
        })
    }

    pub fn from_env() -> Result<Self, String> {
        if std::env::var_os(HOST_CHILD_ENV).is_none() {
            return Err("the check is not running through its per-user host".to_string());
        }
        let dir = std::env::var_os(TOKEN_DIR_ENV)
            .map(PathBuf::from)
            .ok_or_else(|| format!("hosted check is missing {TOKEN_DIR_ENV}"))?;
        let count = hosted_token_count()?;
        let reserve_bytes = parse_env_u64(RESERVE_BYTES_ENV)?;
        if !dir.is_dir() {
            return Err(format!(
                "host memory-token directory {} is unavailable",
                dir.display()
            ));
        }
        Ok(Self {
            dir,
            count,
            reserve_bytes,
            lendable: lendable_bytes,
        })
    }

    pub fn acquire(
        &self,
        tokens: usize,
        leave_free: usize,
        aborted: &dyn Fn() -> bool,
    ) -> Result<MemoryPermit, String> {
        self.acquire_range(tokens, tokens, leave_free, aborted)
    }

    fn acquire_range(
        &self,
        minimum: usize,
        tokens: usize,
        leave_free: usize,
        aborted: &dyn Fn() -> bool,
    ) -> Result<MemoryPermit, String> {
        loop {
            if let Some(permit) = self.admit(minimum, tokens, leave_free, aborted)? {
                return Ok(permit);
            }
            if aborted() {
                return Err(self.refusal(minimum));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Why `tokens` were just refused, as far as the host still says.
    fn refusal(&self, tokens: usize) -> String {
        use td_engine::allocation::{format_in, Alloc};
        let lent = (self.lendable)(self.reserve_bytes) / TOKEN_BYTES;
        let refused = "memory grant cancelled before admission";
        let any = Alloc::UNLIMITED;
        match lent < tokens as u64 {
            true => format_in(
                &any,
                format_args!(
                    "{refused}: the host's memory pays for {lent} of {tokens} token(s) now"
                ),
            ),
            false => format_in(
                &any,
                format_args!("{refused}: fewer than {tokens} token(s) are free"),
            ),
        }
        .unwrap_or_default()
    }

    /// One admission: `minimum` to `tokens` tokens, leaving `leave_free`,
    /// or None when the tokens are short or memory is under pressure. It
    /// waits out only the short admission lock.
    fn admit(
        &self,
        minimum: usize,
        tokens: usize,
        leave_free: usize,
        aborted: &dyn Fn() -> bool,
    ) -> Result<Option<MemoryPermit>, String> {
        self.admit_with_base(minimum, tokens, leave_free, 0, false, aborted)
    }

    fn admit_with_base(
        &self,
        minimum: usize,
        tokens: usize,
        leave_free: usize,
        compiler_base: usize,
        alone: bool,
        aborted: &dyn Fn() -> bool,
    ) -> Result<Option<MemoryPermit>, String> {
        if minimum == 0 || minimum > tokens || tokens.saturating_add(leave_free) > self.count {
            return Err(format!(
                "memory grant asks for {tokens} token(s) plus {leave_free} reserved from a {}-token pool",
                self.count
            ));
        }
        let paths: Vec<PathBuf> = (0..self.count)
            .map(|i| self.dir.join(format!("token-{i}")))
            .collect();
        loop {
            // Selecting several token files and proving `leave_free` is one
            // admission transaction. Without this short lock, concurrent base
            // requests can each observe the same not-yet-claimed free files and
            // collectively consume the gate capacity all of them promised to
            // preserve.
            let admission_path = self.dir.join(ADMISSION_LOCK);
            let admission = OpenOptions::new()
                .append(true)
                .open(&admission_path)
                .map_err(|e| format!("open memory-token admission lock: {e}"))?;
            match crate::sys::flock_try_exclusive(admission.as_raw_fd()) {
                Ok(true) => {}
                Ok(false) => {
                    drop(admission);
                    if aborted() {
                        return Err(
                            "memory grant cancelled before admission: the pool is busy".to_string()
                        );
                    }
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                Err(e) => return Err(format!("lock {}: {e}", admission_path.display())),
            }
            let mut held = Vec::with_capacity(tokens);
            let mut locked_elsewhere = 0usize;
            // Leave low tokens usable by peers limited to the legacy prefix.
            for path in paths.iter().rev() {
                let file = OpenOptions::new()
                    .append(true)
                    .open(path)
                    .map_err(|e| format!("open memory token {}: {e}", path.display()))?;
                match crate::sys::flock_try_exclusive(file.as_raw_fd()) {
                    Ok(true) if held.len() < tokens => held.push(file),
                    Ok(true) => {}
                    Ok(false) => locked_elsewhere = locked_elsewhere.saturating_add(1),
                    Err(e) => return Err(format!("lock memory token {}: {e}", path.display())),
                }
            }
            if alone && locked_elsewhere > compiler_base {
                return Ok(None);
            }
            let available = self.count.saturating_sub(locked_elsewhere + leave_free);
            let memory_tokens = (self.lendable)(self.reserve_bytes) / TOKEN_BYTES;
            let memory_tokens = usize::try_from(memory_tokens).unwrap_or(usize::MAX);
            let width = if compiler_base == 0 {
                available.min(memory_tokens)
            } else {
                plan_loan_tokens(available, memory_tokens, compiler_base)
            };
            held.truncate(width);
            let requested_bytes = (held.len() as u64).saturating_mul(TOKEN_BYTES);
            if held.len() >= minimum {
                drop(admission);
                return Ok(Some(MemoryPermit {
                    _files: held,
                    bytes: requested_bytes,
                }));
            }
            return Ok(None);
        }
    }
}

pub fn base_permit(
    pool: &TokenPool,
    budget: &HostBudget,
    aborted: &dyn Fn() -> bool,
) -> Result<MemoryPermit, String> {
    pool.acquire(budget.base_tokens, budget.gate_tokens, aborted)
}

/// The host holds the base for the whole request. The wrapper holds the
/// extra permit until the image child exits.
pub struct PlanGrant {
    base: usize,
    extra: Option<MemoryPermit>,
}

impl PlanGrant {
    pub fn bytes(&self) -> u64 {
        (self.base as u64)
            .saturating_mul(TOKEN_BYTES)
            .saturating_add(self.extra.as_ref().map_or(0, MemoryPermit::bytes))
    }
}

pub fn plan_permit(aborted: &dyn Fn() -> bool) -> Result<PlanGrant, String> {
    let pool = TokenPool::from_env()?;
    let base = parse_env_usize(BASE_TOKENS_ENV)?;
    let gate = parse_env_usize(GATE_TOKENS_ENV)?;
    let reserve = plan_peer_reserve(base, gate, crate::check_host::placement::current());
    pool.plan_grant(base, reserve, nproc(), aborted)
}

fn plan_peer_reserve(base: usize, gate: usize, placement: &str) -> usize {
    // td-admin serializes jobs and drains this account's host after each one.
    if placement == crate::check_host::placement::ADMIN_BUILD {
        0
    } else {
        base.saturating_add(gate)
    }
}

impl TokenPool {
    fn plan_grant(
        &self,
        base: usize,
        reserve: usize,
        cpus: usize,
        aborted: &dyn Fn() -> bool,
    ) -> Result<PlanGrant, String> {
        let maximum = cpus.max(1).saturating_mul(2);
        if reserve != 0 {
            if let Some(loan) = self.idle_loan(base, maximum, aborted)? {
                return Ok(PlanGrant {
                    base,
                    extra: Some(loan),
                });
            }
        }
        if let Some(spare) = plan_spare_tokens(self.count, base, reserve, maximum) {
            // Like Cargo, run on the admitted base even if no loan is
            // available. Waiting for a loan could strand multiple bases.
            let base = base.min(maximum);
            let extra = if spare >= 2 {
                self.admit_with_base(2, spare, reserve, base, false, aborted)?
            } else {
                None
            };
            return Ok(PlanGrant { base, extra });
        }
        // The pool cannot fit the reserve or the base cannot fund a job.
        let limit = maximum.min(self.count.saturating_sub(base));
        let permit = self.acquire_range(2, limit, 0, aborted)?;
        Ok(PlanGrant {
            base: 0,
            extra: Some(permit),
        })
    }

    // Check for other holders and take the loan in one admission.
    fn idle_loan(
        &self,
        base: usize,
        maximum: usize,
        aborted: &dyn Fn() -> bool,
    ) -> Result<Option<MemoryPermit>, String> {
        match plan_spare_tokens(self.count, base, 0, maximum) {
            Some(spare) if spare >= 2 => self.admit_with_base(2, spare, 0, base, true, aborted),
            _ => Ok(None),
        }
    }

    fn lend_beside_targets(
        &self,
        tokens: usize,
        loans: usize,
        base: usize,
        gate: usize,
    ) -> Option<MemoryPermit> {
        if loans.saturating_add(tokens) > guest_loans(self.count, base, gate) {
            return None;
        }
        self.admit(tokens, tokens, 0, &|| false).ok()?
    }

    /// What a compile alone in its request may add to the base grant, up to
    /// a job for each CPU: in a check `guest` all that is idle, while
    /// nothing but the base is held, and elsewhere what leaves a peer its
    /// base and gate grants. It waits for no token.
    fn compile_loan(
        &self,
        base: usize,
        gate: usize,
        cpus: usize,
        guest: bool,
    ) -> Option<MemoryPermit> {
        let maximum = cpus.max(1).saturating_mul(2);
        if guest {
            if let Ok(Some(loan)) = self.idle_loan(base, maximum, &|| false) {
                return Some(loan);
            }
        }
        self.extra_jobs(base, maximum, base.saturating_add(gate))
    }

    fn extra_jobs(&self, base: usize, maximum: usize, reserve: usize) -> Option<MemoryPermit> {
        let spare = plan_spare_tokens(self.count, base, reserve, maximum)?;
        if spare < 2 {
            return None;
        }
        self.admit_with_base(2, spare, reserve, base, false, &|| false)
            .ok()?
    }
}

/// A single-request guest leaves one token for a store probe. On a
/// shared host the next request still needs its base and first gate.
fn recipe_reserve() -> Result<usize, String> {
    if crate::stage0::forge_mode() {
        Ok(1)
    } else {
        borrow_reserve()
    }
}

pub fn recipe_loan(share: u64, jobs: usize) -> Option<MemoryPermit> {
    let base = usize::try_from(share.div_ceil(TOKEN_BYTES)).ok()?;
    let maximum = jobs.saturating_mul(2);
    if maximum.saturating_sub(base) < 2 {
        return None;
    }
    TokenPool::from_env()
        .ok()?
        .extra_jobs(base, maximum, recipe_reserve().ok()?)
}

// Token availability already excludes the base lock. Live headroom
// does not account for the compiler jobs the base is about to fund.
fn plan_loan_tokens(available: usize, memory_tokens: usize, base: usize) -> usize {
    available.min(memory_tokens.saturating_sub(base)) / 2 * 2
}

fn plan_spare_tokens(count: usize, base: usize, reserve: usize, maximum: usize) -> Option<usize> {
    if base < 2 {
        return None;
    }
    let spare = count.checked_sub(base)?.checked_sub(reserve)?;
    Some(spare.min(maximum.saturating_sub(base)))
}

/// Each additional recipe worker leaves the same reserve as its jobs.
pub fn borrow_permit(tokens: usize, aborted: &dyn Fn() -> bool) -> Result<MemoryPermit, String> {
    let pool = TokenPool::from_env()?;
    pool.acquire(tokens, recipe_reserve()?, aborted)
}

/// `tokens` beyond what this hosted request holds, all or none, from tokens
/// nothing holds now, leaving a base and a gate free; it waits only
/// for the short admission lock, never for tokens. None outside the check
/// host, when that many are not free, or under memory pressure. Each lane
/// of a hosted cargo preflight phase beyond its first takes one.
pub fn borrow_spare(tokens: usize) -> Option<MemoryPermit> {
    let pool = TokenPool::from_env().ok()?;
    pool.admit(tokens, tokens, borrow_reserve().ok()?, &|| false)
        .ok()?
}

/// `borrow_spare`, for a check guest's only request while nothing of it
/// but its preflight lanes runs: no peer's grants are left free.
pub fn borrow_alone(tokens: usize) -> Option<MemoryPermit> {
    let pool = TokenPool::from_env().ok()?;
    let reserve = alone_reserve(tokens, parse_env_usize(BASE_TOKENS_ENV).ok()?);
    pool.admit(tokens, tokens, reserve, &|| false).ok()?
}

/// `borrow_spare`, for a check guest's lanes while its check targets run
/// beside them. The guest serves one request, so the lanes keep back only
/// one gate grant: what is neither the targets' base, nor its twin, nor
/// theirs stays that large, whether a gate holds it yet or not. The caller
/// says what its lanes hold in `loans`, and asks for one at a time.
pub fn borrow_beside_targets(tokens: usize, loans: usize) -> Option<MemoryPermit> {
    let pool = TokenPool::from_env().ok()?;
    let base = parse_env_usize(BASE_TOKENS_ENV).ok()?;
    let gate = parse_env_usize(GATE_TOKENS_ENV).ok()?;
    pool.lend_beside_targets(tokens, loans, base, gate)
}

/// The most a guest's lanes borrow beside its targets.
fn guest_loans(count: usize, base: usize, gate: usize) -> usize {
    count
        .saturating_sub(base.saturating_mul(2))
        .saturating_sub(gate)
}

/// The most loans of `tokens` a guest's lanes ever hold: once its targets,
/// if any run `beside` on the request's base, have ended.
pub fn most_loans(tokens: usize, beside: bool) -> usize {
    let (Ok(count), Ok(base)) = (hosted_token_count(), parse_env_usize(BASE_TOKENS_ENV)) else {
        return 0;
    };
    most_loans_of(count, base, tokens, beside)
}

fn most_loans_of(count: usize, base: usize, tokens: usize, beside: bool) -> usize {
    count
        .saturating_sub(base.max(tokens))
        .saturating_sub(if beside { base } else { 0 })
        .checked_div(tokens)
        .unwrap_or(0)
}

/// Whether the host has more memory free than its reserve. Not so when
/// the kernel does not say.
pub fn reserve_is_free() -> bool {
    parse_env_u64(RESERVE_BYTES_ENV)
        .ok()
        .and_then(memory_admission_bytes)
        .is_some_and(|spare| spare > 0)
}

/// How often a `FreeWatch` looks. A compile's peak lasts longer.
const FREE_POLL: Duration = Duration::from_millis(250);

/// The least memory available during a watch, and how long into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lowest {
    pub bytes: u64,
    pub at: Duration,
}

/// A thread that sees how low the host's available memory falls. Dropped,
/// it ends too.
pub struct FreeWatch {
    stop: std::sync::mpsc::Sender<()>,
    watch: std::thread::JoinHandle<Option<Lowest>>,
}

impl FreeWatch {
    /// None when no thread could start.
    pub fn start() -> Option<Self> {
        Self::of(|| meminfo_value_bytes("MemAvailable:"))
    }

    fn of(free: impl Fn() -> Option<u64> + Send + 'static) -> Option<Self> {
        let started = std::time::Instant::now();
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let watch = std::thread::Builder::new().spawn(move || {
            let mut lowest = None::<Lowest>;
            loop {
                if let Some(bytes) = free() {
                    if lowest.is_none_or(|low| bytes < low.bytes) {
                        lowest = Some(Lowest {
                            bytes,
                            at: started.elapsed(),
                        });
                    }
                }
                match stopped.recv_timeout(FREE_POLL) {
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    _ => return lowest,
                }
            }
        });
        Some(Self {
            stop,
            watch: watch.ok()?,
        })
    }

    /// None when the kernel never said.
    pub fn finish(self) -> Option<Lowest> {
        drop(self.stop);
        std::thread::JoinHandle::join(self.watch).ok().flatten()
    }
}

/// The reserve the pool leaves the host, when this is a hosted run.
pub fn reserve_bytes() -> Option<u64> {
    parse_env_u64(RESERVE_BYTES_ENV).ok()
}

/// What lanes of `tokens` leave free when alone: what the first lane takes
/// beyond the base grant that pays for it, as one job does of a one-token
/// base.
fn alone_reserve(tokens: usize, base: usize) -> usize {
    tokens.saturating_sub(base)
}

/// The tokens a borrower leaves free: one base grant and one gate grant.
fn borrow_reserve() -> Result<usize, String> {
    Ok(parse_env_usize(BASE_TOKENS_ENV)?.saturating_add(parse_env_usize(GATE_TOKENS_ENV)?))
}

/// Bound worker count by the shared-host policy even in a guest, where
/// surplus memory can fund jobs instead of more competing builds.
pub fn borrowable_grants(tokens: usize) -> usize {
    let (Ok(count), Ok(reserve)) = (hosted_token_count(), borrow_reserve()) else {
        return 0;
    };
    borrowable_grants_for(count, reserve, tokens)
}

fn borrowable_grants_for(count: usize, reserve: usize, tokens: usize) -> usize {
    count
        .saturating_sub(reserve.saturating_mul(2))
        .checked_div(tokens)
        .unwrap_or(0)
}

// The running host may have started with a different reserve policy.
// Bound inherited counts by RAM before sizing any token arrays.
fn hosted_token_count() -> Result<usize, String> {
    let count = parse_env_usize(TOKEN_COUNT_ENV)?;
    if !valid_token_count(count, physical_memory()?) {
        return Err(format!(
            "hosted check has invalid {TOKEN_COUNT_ENV}={count}"
        ));
    }
    Ok(count)
}

fn valid_token_count(count: usize, physical: u64) -> bool {
    count > 0 && count as u64 <= physical / TOKEN_BYTES
}

/// The most the host pool issues in all, when this is a hosted run.
pub fn pool_bytes() -> Option<u64> {
    Some(hosted_token_count().ok()? as u64 * TOKEN_BYTES)
}

pub fn hosted_gate_capacity() -> usize {
    if std::env::var_os(HOST_CHILD_ENV).is_none() {
        return 1;
    }
    match (hosted_token_count(), parse_env_usize(GATE_TOKENS_ENV)) {
        (Ok(total), Ok(per_gate)) if per_gate > 0 => total / per_gate,
        _ => 1,
    }
    .max(1)
}

pub fn request_job_budget() -> Option<u64> {
    std::env::var(JOB_BUDGET_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|bytes| *bytes > 0)
}

pub fn jobs_for_budget(bytes: u64, cpu: usize) -> usize {
    usize::try_from(bytes / BUILD_JOB_TOKEN_BYTES)
        .unwrap_or(usize::MAX)
        .max(1)
        .min(cpu.max(1))
}

pub fn build_jobs() -> usize {
    let cpu = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    request_job_budget()
        .map(|bytes| jobs_for_budget(bytes, cpu))
        .unwrap_or(1)
}

/// Jobs for a build nobody granted memory: from FREE bytes and the CPUs. A
/// granted build has its answer already, and one the check host started may
/// not size itself past its admission.
fn ungranted_jobs(
    grant: Option<u64>,
    hosted: bool,
    free: impl FnOnce() -> u64,
    cpu: usize,
) -> Option<usize> {
    (grant.is_none() && !hosted).then(|| jobs_for_budget(free(), cpu))
}

/// [`ungranted_jobs`] from the memory free now, past the check host's
/// reserve, saying so. Nothing is reserved: two such builds can overcommit,
/// which is why the image commands ask the host instead.
fn standalone_jobs() -> Option<usize> {
    let free = || {
        physical_memory()
            .ok()
            .and_then(|physical| memory_admission_bytes((physical / 4).max(MIN_RESERVE_BYTES)))
            .unwrap_or(0)
    };
    let jobs = ungranted_jobs(
        request_job_budget(),
        std::env::var_os(HOST_CHILD_ENV).is_some(),
        free,
        nproc(),
    )?;
    eprintln!("td-builder: no memory grant; {jobs} compiler job(s) from the CPUs and free memory");
    Some(jobs)
}

/// What one compile that is a whole command's work, such as placing a tool,
/// may take, for as long as it lives. Ask only when compiling.
pub struct CompileGrant {
    jobs: usize,
    _loan: Option<MemoryPermit>,
}

impl CompileGrant {
    pub fn jobs(&self) -> usize {
        self.jobs
    }
}

/// The request's own grant with what the pool lends now, or a standalone
/// build's size. `guest` when no other request can come to this host.
pub fn compile_grant(guest: bool) -> CompileGrant {
    if let Some(jobs) = standalone_jobs() {
        return CompileGrant { jobs, _loan: None };
    }
    let loan = || {
        let pool = TokenPool::from_env().ok()?;
        let base = parse_env_usize(BASE_TOKENS_ENV).ok()?;
        let gate = parse_env_usize(GATE_TOKENS_ENV).ok()?;
        pool.compile_loan(base, gate, nproc(), guest)
    };
    let own = build_jobs();
    let (Some(bytes), Some(loan)) = (request_job_budget(), loan()) else {
        return CompileGrant {
            jobs: own,
            _loan: None,
        };
    };
    let jobs = jobs_for_budget(bytes.saturating_add(loan.bytes()), nproc());
    eprintln!(
        "td-builder: {jobs} compiler jobs, {} MiB of memory lent beside the request's grant",
        loan.bytes() / (1024 * 1024)
    );
    CompileGrant {
        jobs,
        _loan: Some(loan),
    }
}

/// Pass a standalone build's own size on as its grant, so every step and
/// worker of the plan reads one figure.
pub fn adopt_standalone_budget() {
    let Some(jobs) = standalone_jobs() else {
        return;
    };
    let mut text = [0; 32];
    let bytes = (jobs as u64).saturating_mul(BUILD_JOB_TOKEN_BYTES);
    if let Ok(text) = allocation::format_into(&mut text, format_args!("{bytes}")) {
        std::env::set_var(JOB_BUDGET_ENV, text);
    }
}

/// The live cancellation backstop keeps a proportional emergency margin from
/// host-wide MemAvailable and a fixed 2-GiB margin inside each nested finite
/// envelope. Taking one minimum and comparing it with the host margin would
/// spend the proportional reserve twice inside a per-user/container limit.
pub fn emergency_memory_available(global_emergency: u64) -> Option<bool> {
    if meminfo_value_bytes("MemAvailable:")? < global_emergency {
        return Some(false);
    }
    if let Some(nodes) = current_cgroup_ancestors() {
        for node in nodes {
            let max = read_limit(&node.join("memory.max")).ok()?;
            if let Some(max) = max {
                let current = read_number(&node.join("memory.current"))?;
                if max.saturating_sub(current) < MIN_RESERVE_BYTES {
                    return Some(false);
                }
            }
        }
    }
    for node in v1_memory_cgroup_ancestors().ok()? {
        let limit = read_required_number(&node.join("memory.limit_in_bytes")).ok()?;
        let current = read_required_number(&node.join("memory.usage_in_bytes")).ok()?;
        if limit.saturating_sub(current) < MIN_RESERVE_BYTES {
            return Some(false);
        }
    }
    Some(true)
}

/// What the host can lend now beyond `reserve`: nothing under pressure.
fn lendable_bytes(reserve: u64) -> u64 {
    let calm = memory_psi_some_avg10()
        .map(|pressure| pressure < MEMORY_PSI_LIMIT)
        .unwrap_or(true);
    match calm {
        true => memory_admission_bytes(reserve).unwrap_or(0),
        false => 0,
    }
}

fn memory_admission_bytes(global_reserve: u64) -> Option<u64> {
    let mut available = meminfo_value_bytes("MemAvailable:")?.saturating_sub(global_reserve);
    if let Some(nodes) = current_cgroup_ancestors() {
        for node in nodes {
            let limit = read_limit(&node.join("memory.max")).ok()?;
            if let Some(limit) = limit {
                let current = read_number(&node.join("memory.current"))?;
                available = available.min(
                    limit
                        .saturating_sub(current)
                        .saturating_sub(MIN_RESERVE_BYTES),
                );
            }
        }
    }
    for node in v1_memory_cgroup_ancestors().ok()? {
        let limit = read_required_number(&node.join("memory.limit_in_bytes")).ok()?;
        let current = read_required_number(&node.join("memory.usage_in_bytes")).ok()?;
        available = available.min(
            limit
                .saturating_sub(current)
                .saturating_sub(MIN_RESERVE_BYTES),
        );
    }
    Some(available)
}

fn current_cgroup_ancestors() -> Option<Vec<PathBuf>> {
    let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let rel = text.lines().find_map(|line| line.strip_prefix("0::"))?;
    let mut path = Path::new("/sys/fs/cgroup").join(rel.trim_start_matches('/'));
    let root = Path::new("/sys/fs/cgroup");
    let mut out = Vec::new();
    loop {
        out.push(path.clone());
        if path == root {
            break;
        }
        path = path.parent()?.to_path_buf();
        if !path.starts_with(root) {
            return None;
        }
    }
    Some(out)
}

fn decode_mount_field(value: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;

    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes.get(index) == Some(&b'\\') {
            let a = bytes.get(index.saturating_add(1)).copied();
            let b = bytes.get(index.saturating_add(2)).copied();
            let c = bytes.get(index.saturating_add(3)).copied();
            if let (Some(a), Some(b), Some(c)) = (a, b, c) {
                if (b'0'..=b'7').contains(&a)
                    && (b'0'..=b'7').contains(&b)
                    && (b'0'..=b'7').contains(&c)
                {
                    decoded.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
                    index = index.saturating_add(4);
                    continue;
                }
            }
        }
        if let Some(byte) = bytes.get(index) {
            decoded.push(*byte);
        }
        index = index.saturating_add(1);
    }
    PathBuf::from(std::ffi::OsString::from_vec(decoded))
}

fn v1_memory_membership(cgroups: &str) -> Result<Option<PathBuf>, String> {
    let mut membership: Option<PathBuf> = None;
    for line in cgroups.lines() {
        let mut fields = line.splitn(3, ':');
        let hierarchy = fields.next();
        let controllers = fields.next();
        let path = fields.next();
        let (Some(hierarchy), Some(controllers), Some(path)) = (hierarchy, controllers, path)
        else {
            continue;
        };
        if hierarchy == "0"
            || !controllers
                .split(',')
                .any(|controller| controller == "memory")
        {
            continue;
        }
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err("v1 memory cgroup membership is not absolute".to_string());
        }
        match &membership {
            Some(existing) if existing != &path => {
                return Err("v1 memory controller has conflicting memberships".to_string())
            }
            Some(_) => {}
            None => membership = Some(path),
        }
    }
    Ok(membership)
}

fn v1_memory_mount(mountinfo: &str) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let mut mounts = Vec::new();
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let mut left_fields = left.split_whitespace();
        let root = left_fields.nth(3);
        let mountpoint = left_fields.next();
        let mut right_fields = right.split_whitespace();
        let fs_type = right_fields.next();
        let _source = right_fields.next();
        let super_options = right_fields.next();
        let (Some(root), Some(mountpoint), Some("cgroup"), Some(super_options)) =
            (root, mountpoint, fs_type, super_options)
        else {
            continue;
        };
        if super_options.split(',').any(|option| option == "memory") {
            mounts.push((decode_mount_field(root), decode_mount_field(mountpoint)));
        }
    }
    match mounts.as_slice() {
        [] => Ok(None),
        [mount] => Ok(Some(mount.clone())),
        _ => Err("v1 memory controller has multiple mounted hierarchies".to_string()),
    }
}

fn v1_memory_cgroup_ancestors_from(cgroups: &str, mountinfo: &str) -> Result<Vec<PathBuf>, String> {
    let Some(membership) = v1_memory_membership(cgroups)? else {
        return Ok(Vec::new());
    };
    let Some((mount_root, mountpoint)) = v1_memory_mount(mountinfo)? else {
        return Err("active v1 memory controller has no visible cgroup mount".to_string());
    };
    // A cgroup namespace or subtree bind can hide finite ancestors. v1 does not
    // expose their live usage through the child, so treating the visible root as
    // the whole envelope could over-admit when a sibling consumes the parent.
    if mount_root != Path::new("/") {
        return Err(format!(
            "v1 memory cgroup mount {} hides ancestors above {}",
            mountpoint.display(),
            mount_root.display()
        ));
    }
    let relative = membership.strip_prefix(Path::new("/")).map_err(|_| {
        format!(
            "v1 memory membership {} is outside its hierarchy root",
            membership.display()
        )
    })?;
    let mut path = mountpoint.join(relative);
    if !path.starts_with(&mountpoint) {
        return Err("v1 memory cgroup path escapes its mounted hierarchy".to_string());
    }
    let mut out = Vec::new();
    loop {
        out.push(path.clone());
        if path == mountpoint {
            break;
        }
        path = path
            .parent()
            .ok_or_else(|| "v1 memory cgroup path has no mounted-hierarchy parent".to_string())?
            .to_path_buf();
        if !path.starts_with(&mountpoint) {
            return Err("v1 memory cgroup ancestor escapes its mounted hierarchy".to_string());
        }
    }
    Ok(out)
}

fn v1_memory_cgroup_ancestors() -> Result<Vec<PathBuf>, String> {
    let cgroups = std::fs::read_to_string("/proc/self/cgroup")
        .map_err(|e| format!("read /proc/self/cgroup for v1 memory accounting: {e}"))?;
    if v1_memory_membership(&cgroups)?.is_none() {
        return Ok(Vec::new());
    }
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")
        .map_err(|e| format!("read /proc/self/mountinfo for v1 memory accounting: {e}"))?;
    v1_memory_cgroup_ancestors_from(&cgroups, &mountinfo)
}

fn read_limit(path: &Path) -> Result<Option<u64>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let value = raw.trim();
    if value == "max" {
        Ok(None)
    } else {
        value
            .parse()
            .map(Some)
            .map_err(|_| format!("{} contains a malformed memory limit", path.display()))
    }
}

fn read_number(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn read_required_number(path: &Path) -> Result<u64, String> {
    std::fs::read_to_string(path)
        .map_err(|e| format!("read {}: {e}", path.display()))?
        .trim()
        .parse()
        .map_err(|_| format!("{} contains a malformed memory value", path.display()))
}

fn memory_psi_some_avg10() -> Option<f64> {
    let text = std::fs::read_to_string("/proc/pressure/memory").ok()?;
    let line = text.lines().find(|line| line.starts_with("some "))?;
    line.split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse()
        .ok()
}

fn parse_env_usize(name: &str) -> Result<usize, String> {
    std::env::var(name)
        .map_err(|_| format!("hosted check is missing {name}"))?
        .parse::<usize>()
        .map_err(|_| format!("hosted check has invalid {name}"))
}

fn parse_env_u64(name: &str) -> Result<u64, String> {
    std::env::var(name)
        .map_err(|_| format!("hosted check is missing {name}"))?
        .parse::<u64>()
        .map_err(|_| format!("hosted check has invalid {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_ungranted_unhosted_build_sizes_itself() {
        let free = || 11 * GIB;
        assert_eq!(ungranted_jobs(None, false, free, 8), Some(5));
        assert_eq!(ungranted_jobs(None, false, free, 2), Some(2));
        assert_eq!(ungranted_jobs(None, false, || 0, 8), Some(1));
        // The check host's child without a grant keeps `build_jobs`' one job,
        // and neither it nor a granted build reads the memory figures.
        let unread = || -> u64 { panic!("read the free memory") };
        assert_eq!(ungranted_jobs(None, true, unread, 8), None);
        assert_eq!(ungranted_jobs(Some(4 * GIB), false, unread, 8), None);
        assert_eq!(ungranted_jobs(Some(4 * GIB), true, unread, 8), None);
    }

    #[test]
    fn jobs_follow_memory_before_cpu() {
        assert_eq!(jobs_for_budget(1, 16), 1);
        assert_eq!(jobs_for_budget(4 * GIB, 16), 2);
        assert_eq!(jobs_for_budget(0, 16), 1);
        // The 32-token host: a request's 4+8 held and 4+8 left free leave
        // room for two 4-token borrows; a smaller pool for none.
        assert_eq!(borrowable_grants_for(32, 12, 4), 2);
        assert_eq!(borrowable_grants_for(24, 12, 4), 0);
        assert_eq!(borrowable_grants_for(64, 12, 4), 10);
        assert_eq!(borrowable_grants_for(32, 12, 0), 0);
        assert_eq!(jobs_for_budget(64 * GIB, 3), 3);
    }

    #[test]
    fn host_pool_scales_with_physical_memory_in_whole_gib() {
        assert!(HostBudget::from_observed(4 * GIB, &[]).is_err());
        for (gib, tokens) in [
            (5, 3),
            (6, 4),
            (8, 6),
            (16, 12),
            (30, 22),
            (32, 24),
            (62, 46),
            (64, 48),
            (128, 96),
            (256, 192),
        ] {
            let budget = HostBudget::from_observed(gib * GIB, &[]).unwrap();
            assert_eq!(budget.token_count, tokens, "{gib} GiB host");
            assert_eq!(budget.work_bytes, tokens as u64 * GIB);
            assert_eq!(budget.reserve_bytes, (gib * GIB / 4).max(2 * GIB));
        }
    }

    /// What a guest's pool lends its lanes beside its targets, by size: as
    /// many loans of `LANE` as leave one gate its grant, whether the gate
    /// asks before them or after, and the rest once the targets end. A
    /// guest too small to lend the twin runs its targets later.
    #[test]
    fn a_guests_lanes_beside_its_targets_always_leave_a_gate_its_grant() {
        const LANE: usize = 4;
        for (gib, count, twin, beside, after) in [
            (24, 17, false, 0, 0),
            (28, 20, true, 1, 3),
            (32, 23, true, 1, 3),
            (40, 29, true, 3, 3),
            (48, 35, true, 3, 3),
        ] {
            let mut budget = HostBudget::from_observed(gib * GIB - GIB / 4, &[]).unwrap();
            let (base, gate) = (budget.base_tokens, budget.gate_tokens);
            assert_eq!((budget.token_count, base, gate), (count, LANE, 8));
            budget.reserve_bytes = 0;
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            let late = || std::time::Instant::now() > deadline;
            for gate_first in [true, false] {
                let temp = crate::test_temp::TempDir::new("td-guest-lanes").unwrap();
                let pool = TokenPool::create(&temp, &budget).unwrap();
                let _base = pool.acquire(base, 0, &late).unwrap();
                let lent = base + base + gate + base <= count;
                assert_eq!(lent, twin, "{gib} GiB guest");
                if !twin {
                    continue;
                }
                let _twin = pool.acquire(base, base + gate, &late).unwrap();
                let ask = || pool.acquire(gate, 0, &late).unwrap();
                let early = gate_first.then(ask);
                let mut loans = Vec::new();
                // A sibling test's forked child can hold copies of the
                // locks for a moment.
                while loans.len() < beside {
                    match pool.lend_beside_targets(LANE, loans.len() * LANE, base, gate) {
                        Some(loan) => loans.push(loan),
                        None => assert!(!late(), "{gib} GiB guest: {} loans", loans.len()),
                    }
                }
                let held = loans.len() * LANE;
                let more = held + LANE <= guest_loans(count, base, gate);
                // Lanes past the third loan are past `MAX_CARGO_GROUPS`.
                assert_eq!(more, gib == 48, "{gib} GiB guest");
                if !more {
                    let past = pool.lend_beside_targets(LANE, held, base, gate);
                    assert!(past.is_none(), "{gib} GiB guest: the gate's grant was lent");
                }
                drop(early.unwrap_or_else(ask));
                // The targets have ended.
                assert_eq!(most_loans_of(count, base, LANE, true).min(3), after);
                while loans.len() < after {
                    loans.push(
                        pool.acquire(LANE, alone_reserve(LANE, base), &late)
                            .unwrap(),
                    );
                }
            }
        }
    }

    /// The four largest commands at once, by what each took at most with
    /// two build jobs (2026-12-27, 16 CPUs), beside a full gate and the
    /// targets' base: within the pool, so above the reserve.
    #[test]
    fn a_guests_largest_commands_fit_together_beside_a_gate() {
        const MIB: u64 = 1024 * 1024;
        const LARGEST: &[(&str, u64)] = &[
            ("td-mta", 2905),
            ("workspace", 1985),
            ("td-db-server", 1058),
            ("td-forge", 1520),
        ];
        let lane = 4 * GIB;
        assert!(LARGEST.iter().all(|(_, mib)| mib * MIB <= lane));
        let together: u64 = LARGEST.iter().map(|(_, mib)| mib * MIB).sum();
        for (gib, beside) in [(24, false), (40, true), (48, true)] {
            let physical = gib * GIB - GIB / 4;
            let budget = HostBudget::from_observed(physical, &[]).unwrap();
            let targets = match beside {
                true => (budget.base_tokens + budget.gate_tokens) as u64 * TOKEN_BYTES,
                false => 0,
            };
            assert!(together + targets <= budget.work_bytes, "{gib} GiB guest");
            assert!(together + targets + budget.reserve_bytes <= physical);
        }
    }

    #[test]
    fn a_free_watch_keeps_the_lowest_figure_and_when() {
        let left = std::sync::Mutex::new(vec![Some(9), None, Some(4), Some(7)]);
        let left = std::sync::Arc::new(left);
        let figures = std::sync::Arc::clone(&left);
        let watch = FreeWatch::of(move || figures.lock().unwrap().pop().flatten()).unwrap();
        while !left.lock().unwrap().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let lowest = watch.finish().unwrap();
        assert_eq!(lowest.bytes, 4);
        assert!(lowest.at >= FREE_POLL, "{lowest:?}");
        assert_eq!(FreeWatch::of(|| None).unwrap().finish(), None);
    }

    /// How many lanes of one job a check guest's pool pays for, by what a
    /// borrower leaves: a peer's grants stop every loan, and without them
    /// the lanes together hold their 2 GiB each.
    #[test]
    fn a_check_guest_pays_for_its_lanes_without_a_peer_reserve() {
        const JOB: usize = 2;
        // The kernel keeps some of each guest's memory from MemTotal.
        for (gib, pool, lane, lanes, spare) in [
            (24, (17, 4, 8), 4, 4, 0),
            (16, (11, 2, 8), 2, 4, 1),
            (8, (5, 1, 4), 2, 2, 0),
        ] {
            let mut budget = HostBudget::from_observed(gib * GIB - GIB / 4, &[]).unwrap();
            let (count, base) = (budget.token_count, budget.base_tokens);
            assert_eq!((count, base, budget.gate_tokens), pool);
            let temp = crate::test_temp::TempDir::new("td-guest-pool").unwrap();
            budget.reserve_bytes = 0;
            let pool = TokenPool::create(&temp, &budget).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            let late = || std::time::Instant::now() > deadline;
            let refused = |reserve| pool.acquire(JOB, reserve, &|| true).is_err();
            let _base = pool.acquire(base, 0, &late).unwrap();
            assert!(refused(base + budget.gate_tokens));
            let alone = alone_reserve(lane, base);
            let _loans: Vec<_> = (1..lanes)
                .map(|_| pool.acquire(lane, alone, &late).unwrap())
                .collect();
            assert!(lanes * lane <= count);
            // As many as the run plans, unless its CPUs bound it.
            assert_eq!(most_loans_of(count, base, lane, false).min(3), lanes - 1);
            // Then single jobs, as far as the pool goes.
            let alone = alone_reserve(JOB, base);
            let _jobs: Vec<_> = (0..spare)
                .map(|_| pool.acquire(JOB, alone, &late).unwrap())
                .collect();
            assert!(refused(alone), "{gib} GiB guest");
        }
    }

    #[test]
    fn inherited_pool_is_bounded_by_ram_even_above_64_tokens() {
        let physical = 128 * GIB;
        assert!(valid_token_count(96, physical));
        assert!(!valid_token_count(0, physical));
        assert!(!valid_token_count(129, physical));
        assert!(!valid_token_count(usize::MAX, physical));
    }

    #[test]
    fn a_grant_is_no_wider_than_what_the_host_lends_beyond_the_reserve() {
        let temp = crate::test_temp::TempDir::new("td-lendable").unwrap();
        let budget = HostBudget {
            work_bytes: 6 * TOKEN_BYTES,
            reserve_bytes: 3 * TOKEN_BYTES,
            token_count: 6,
            base_tokens: 1,
            gate_tokens: 2,
        };
        let mut pool = TokenPool::create(&temp, &budget).unwrap();
        // A sibling test's forked child can hold copies of the locks, so a
        // grant shorter than expected is asked again.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let late = || std::time::Instant::now() > deadline;
        pool.lendable = |reserve| {
            assert_eq!(reserve, 3 * TOKEN_BYTES);
            3 * TOKEN_BYTES - 1
        };
        assert!(pool.admit(3, 3, 0, &late).unwrap().is_none());
        let grant = loop {
            match pool.admit(1, 6, 0, &late).unwrap() {
                Some(grant) if grant.bytes() == 2 * TOKEN_BYTES => break grant,
                shorter => assert!(!late(), "{shorter:?}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        drop(grant);
        pool.lendable = |_| 0;
        assert!(pool.admit(1, 1, 0, &late).unwrap().is_none());
        let refused = pool.acquire(1, 0, &|| true).unwrap_err();
        assert!(refused.contains("pays for 0 of 1 token"), "{refused}");
    }

    #[test]
    fn large_pool_admits_and_releases_tokens_past_the_old_limit() {
        let temp = crate::test_temp::TempDir::new("td-large-pool").unwrap();
        let mut budget = HostBudget::from_observed(128 * GIB, &[]).unwrap();
        budget.reserve_bytes = 0;
        let pool = TokenPool::create(&temp, &budget).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let late = || std::time::Instant::now() > deadline;
        let last = pool.dir.join("token-95");
        let lock = File::open(last).unwrap();
        assert!(crate::sys::flock_try_exclusive(lock.as_raw_fd()).unwrap());
        assert!(pool.admit(1, 1, 95, &late).unwrap().is_none());
        drop(lock);
        let permit = pool.acquire(1, 95, &late).unwrap();
        assert_eq!(permit.bytes(), GIB);
    }

    #[test]
    fn discovered_budget_keeps_a_gate_available_after_base_grants() {
        for total in 3..=192 {
            let headroom = (total + 2) * GIB;
            let budget = HostBudget::from_observed(256 * GIB, &[headroom]).unwrap();
            assert_eq!(budget.work_bytes, total * GIB);
            assert!(budget.base_tokens + budget.gate_tokens <= budget.token_count);
        }
    }

    #[test]
    fn finite_ancestor_headroom_scales_the_user_pool_without_spending_host_reserve_twice() {
        let budget = HostBudget::from_observed(64 * GIB, &[11 * GIB]).unwrap();
        assert_eq!(budget.reserve_bytes, 16 * GIB);
        assert_eq!(budget.work_bytes, 9 * GIB);
        assert_eq!(budget.token_count, 9);
        assert_eq!(budget.base_tokens, 2);
        assert_eq!(budget.gate_tokens, 7);
    }

    #[test]
    fn a_three_gib_envelope_runs_one_serialized_low_memory_gate() {
        let budget = HostBudget::from_observed(64 * GIB, &[5 * GIB]).unwrap();
        assert_eq!(budget.work_bytes, 3 * GIB);
        assert_eq!(budget.token_count, 3);
        assert_eq!(budget.base_tokens, 1);
        assert_eq!(budget.gate_tokens, 2);
        assert_eq!(jobs_for_budget(2 * TOKEN_BYTES, 16), 1);
    }

    #[test]
    fn v1_memory_controller_maps_every_visible_ancestor() {
        let cgroups =
            "7:cpu,cpuacct:/user.slice/session.scope\n5:memory:/user.slice/session.scope\n";
        let mountinfo = "31 24 0:27 / /sys/fs/cgroup/memory rw,nosuid,nodev,noexec,relatime - cgroup cgroup rw,memory\n";

        assert_eq!(
            v1_memory_cgroup_ancestors_from(cgroups, mountinfo).unwrap(),
            [
                PathBuf::from("/sys/fs/cgroup/memory/user.slice/session.scope"),
                PathBuf::from("/sys/fs/cgroup/memory/user.slice"),
                PathBuf::from("/sys/fs/cgroup/memory"),
            ]
        );
    }

    #[test]
    fn hybrid_hierarchy_still_accounts_its_v1_memory_controller() {
        let cgroups = "0::/user.slice/session.scope\n5:memory,blkio:/legacy/session.scope\n";
        let mountinfo = "31 24 0:27 / /sys/fs/cgroup/memory rw - cgroup cgroup rw,memory,blkio\n32 24 0:28 / /sys/fs/cgroup/unified rw - cgroup2 cgroup rw\n";

        assert_eq!(
            v1_memory_cgroup_ancestors_from(cgroups, mountinfo).unwrap(),
            [
                PathBuf::from("/sys/fs/cgroup/memory/legacy/session.scope"),
                PathBuf::from("/sys/fs/cgroup/memory/legacy"),
                PathBuf::from("/sys/fs/cgroup/memory"),
            ]
        );
    }

    #[test]
    fn v1_memory_subtree_mount_fails_closed_when_ancestors_are_hidden() {
        let cgroups = "5:memory:/docker/container\n";
        let mountinfo =
            "31 24 0:27 /docker/container /sys/fs/cgroup/memory rw - cgroup cgroup rw,memory\n";

        let error = v1_memory_cgroup_ancestors_from(cgroups, mountinfo).unwrap_err();
        assert!(error.contains("hides ancestors"), "{error}");
    }

    #[test]
    fn a_host_without_a_v1_memory_controller_keeps_the_v2_only_path() {
        let cgroups = "0::/user.slice/session.scope\n7:cpu,cpuacct:/user.slice/session.scope\n";

        assert!(v1_memory_cgroup_ancestors_from(cgroups, "")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn standalone_plan_jobs_follow_cpu_and_pool_capacity() {
        assert_eq!(plan_spare_tokens(32, 4, 12, 32), Some(16));
        assert_eq!(plan_spare_tokens(32, 4, 12, 8), Some(4));
        assert_eq!(plan_spare_tokens(32, 4, 12, 2), Some(0));
        assert_eq!(plan_spare_tokens(16, 4, 12, 32), Some(0));
        assert_eq!(plan_spare_tokens(8, 2, 8, 32), None);
        assert_eq!(plan_spare_tokens(3, 1, 3, 32), None);
    }

    /// A loan of `want` bytes, asked for until it is that large. A sibling
    /// test's forked child can hold copies of a pool's locks until it execs
    /// or exits, and so shrink or refuse a loan that is asked for once. It
    /// never makes one larger, so that fails at once.
    fn lent<T>(want: u64, bytes: impl Fn(&T) -> u64, ask: impl Fn() -> Option<T>) -> T {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let loan = ask();
            let got = loan.as_ref().map_or(0, &bytes);
            assert!(got <= want, "{got} of {want} bytes were lent");
            match loan {
                Some(loan) if got == want => return loan,
                _ => assert!(std::time::Instant::now() < deadline, "only {got} of {want}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A tool's compile takes a guest's idle memory while the request holds
    /// its base alone, and beside anything else only what a peer's grants
    /// leave.
    #[test]
    fn a_tool_compile_borrows_what_is_idle() {
        // Guests of 16 and 24 GiB with eight CPUs, then a 32 GiB host.
        assert_eq!(plan_spare_tokens(11, 2, 0, 16), Some(9));
        assert_eq!(plan_spare_tokens(17, 4, 0, 16), Some(12));
        assert_eq!(plan_spare_tokens(23, 4, 12, 16), Some(7));
        let temp = crate::test_temp::TempDir::new("td-tool-loan").unwrap();
        // Few enough tokens for any test machine's memory.
        let budget = HostBudget {
            work_bytes: 4 * TOKEN_BYTES,
            reserve_bytes: 0,
            token_count: 4,
            base_tokens: 2,
            gate_tokens: 2,
        };
        let pool = TokenPool::create(&temp, &budget).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let late = || std::time::Instant::now() > deadline;
        let _base = pool.acquire(2, 0, &late).unwrap();
        let lent = |guest| {
            pool.compile_loan(2, 2, 8, guest)
                .map(|loan| loan.bytes() / TOKEN_BYTES)
        };
        // Memory pressure can refuse one for a moment.
        while lent(true) != Some(2) {
            assert!(!late(), "an idle guest lends nothing");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(lent(false), None);
        // One preflight lane, and the rest of the pool is no longer idle.
        let wide = HostBudget {
            token_count: 5,
            ..budget
        };
        let pool = TokenPool::create(&temp, &wide).unwrap();
        let _lane = pool.acquire(1, 0, &late).unwrap();
        assert!(pool.compile_loan(2, 2, 8, true).is_none());
        assert_eq!(pool.acquire(2, 0, &late).unwrap().bytes(), 2 * TOKEN_BYTES);
    }

    #[test]
    fn a_recipe_check_adds_jobs_only_while_the_pool_can_pay() {
        let temp = crate::test_temp::TempDir::new("td-check-jobs").unwrap();
        let budget = HostBudget::from_observed(40 * GIB, &[]).unwrap();
        let mut pool = TokenPool::create(&temp, &budget).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let late = || std::time::Instant::now() > deadline;
        let _request = base_permit(&pool, &budget, &late).unwrap();
        let _gate = pool.acquire(8, 0, &late).unwrap();
        // Each worker has four tokens of the gate already.
        let loan = lent(6 * GIB, MemoryPermit::bytes, || pool.extra_jobs(4, 10, 1));
        assert!(pool.extra_jobs(4, 10, 12).is_none());
        let other = lent(10 * GIB, MemoryPermit::bytes, || pool.extra_jobs(4, 32, 1));
        let _probe = pool.acquire(1, 0, &late).unwrap();
        assert!(pool.extra_jobs(4, 10, 1).is_none());
        drop((loan, other));
        let _returned = pool.acquire(16, 0, &late).unwrap();
        pool.lendable = |_| 5 * GIB;
        drop(_returned);
        assert!(pool.extra_jobs(4, 10, 1).is_none());
    }

    #[test]
    fn image_loan_counts_the_base_against_headroom_and_rounds_down() {
        assert_eq!(plan_loan_tokens(16, 6, 4), 2);
        assert_eq!(plan_loan_tokens(16, 7, 4), 2);
        assert_eq!(plan_loan_tokens(3, 32, 4), 2);
        assert_eq!(plan_loan_tokens(16, 3, 4), 0);
        assert_eq!(plan_loan_tokens(16, 32, 4), 16);
    }

    #[test]
    fn admin_build_can_borrow_the_peer_reserve_within_live_headroom() {
        let budget = HostBudget::from_observed(30 * GIB, &[]).unwrap();
        let base = budget.base_tokens;
        let jobs = |placement, headroom| {
            let reserve = plan_peer_reserve(base, budget.gate_tokens, placement);
            let spare = plan_spare_tokens(budget.token_count, base, reserve, 32).unwrap();
            let tokens = base + plan_loan_tokens(spare, headroom, base);
            jobs_for_budget(tokens as u64 * TOKEN_BYTES, 16)
        };
        for shared in ["builders", "session", "unknown"] {
            assert_eq!(jobs(shared, 22), 5);
        }
        assert_eq!(jobs("admin-build", 22), 11);
        assert_eq!(jobs("admin-build", 17), 8);
        assert_eq!(jobs("admin-build", 4), 2);
    }

    #[test]
    fn image_budget_on_one_cpu_uses_only_half_a_four_token_base() {
        let temp = crate::test_temp::TempDir::new("td-plan-one-cpu").unwrap();
        let budget = HostBudget::from_observed(64 * GIB, &[]).unwrap();
        let pool = TokenPool::create(&temp, &budget).unwrap();
        let plan = pool.plan_grant(4, 12, 1, &|| true).unwrap();
        assert_eq!(plan.bytes(), BUILD_JOB_TOKEN_BYTES);
    }

    #[test]
    fn idle_image_build_uses_eight_cpus_within_live_headroom() {
        let temp = crate::test_temp::TempDir::new("td-plan-idle").unwrap();
        let budget = HostBudget::from_observed(24 * GIB, &[]).unwrap();
        let pool = TokenPool::create(&temp.join("free"), &budget).unwrap();
        let base = budget.base_tokens;
        let reserve = plan_peer_reserve(base, budget.gate_tokens, "builders");
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let late = || std::time::Instant::now() > deadline;
        let _base = base_permit(&pool, &budget, &late).unwrap();
        let _plan = lent(8 * BUILD_JOB_TOKEN_BYTES, PlanGrant::bytes, || {
            Some(pool.plan_grant(base, reserve, 8, &late).unwrap())
        });
        assert!(pool.admit(3, 3, 0, &late).unwrap().is_none());

        let mut limited = TokenPool::create(&temp.join("limited"), &budget).unwrap();
        limited.lendable = |_| 11 * GIB;
        let _base = base_permit(&limited, &budget, &late).unwrap();
        let _plan = lent(5 * BUILD_JOB_TOKEN_BYTES, PlanGrant::bytes, || {
            Some(limited.plan_grant(base, reserve, 8, &late).unwrap())
        });
    }

    #[test]
    fn image_build_leaves_a_request_and_its_gate_free_when_busy() {
        let temp = crate::test_temp::TempDir::new("td-plan-reserve").unwrap();
        let budget = HostBudget {
            work_bytes: 9 * TOKEN_BYTES,
            reserve_bytes: 0,
            token_count: 9,
            base_tokens: 2,
            gate_tokens: 2,
        };
        let pool = TokenPool::create(&temp, &budget).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let late = || std::time::Instant::now() > deadline;
        let _base = base_permit(&pool, &budget, &late).unwrap();
        let _other = pool.acquire(1, 0, &late).unwrap();
        let _busy = pool.acquire(2, 0, &late).unwrap();
        let reserve = plan_peer_reserve(2, 2, "builders");
        let plan = pool.plan_grant(2, reserve, 8, &late).unwrap();
        assert_eq!(plan.bytes(), 2 * TOKEN_BYTES);
        let _peer = base_permit(&pool, &budget, &late).unwrap();
        let _gate = pool.acquire(2, 0, &late).unwrap();
        drop((_busy, _peer, _gate, plan));
        // The loan is optional and sibling forks can briefly retain locks.
        let wide = loop {
            let plan = pool.plan_grant(2, reserve, 8, &late).unwrap();
            if plan.bytes() > 2 * TOKEN_BYTES {
                break plan;
            }
            assert!(!late(), "no compiler loan");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(wide.bytes(), 4 * TOKEN_BYTES);
        let _peer = base_permit(&pool, &budget, &late).unwrap();
        let _gate = pool.acquire(2, 0, &late).unwrap();
        assert!(pool.admit(1, 1, 0, &late).unwrap().is_none());
        drop(wide);
        let _freed = pool.acquire(2, 0, &late).unwrap();
    }

    #[test]
    fn variable_grants_shrink_for_peers_and_release_their_locks() {
        let temp = crate::test_temp::TempDir::new("td-plan-memory").unwrap();
        let budget = HostBudget {
            work_bytes: 3 * TOKEN_BYTES,
            reserve_bytes: 0,
            token_count: 3,
            base_tokens: 1,
            gate_tokens: 2,
        };
        let pool = TokenPool::create(&temp, &budget).unwrap();
        // A sibling test's forked child can hold copies of this pool's
        // locks until it execs or exits (`contain_pid_namespace`'s waiter,
        // in this binary, never execs), so an expected grant waits for its
        // full size, within a minute. A copy can only shrink a grant, so a
        // larger one fails at once.
        let size = |minimum: usize, tokens: usize, want: usize| {
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            let late = || std::time::Instant::now() > deadline;
            let want = want as u64 * TOKEN_BYTES;
            loop {
                let grant = pool.acquire_range(minimum, tokens, 0, &late).unwrap();
                assert!(grant.bytes() <= want, "granted {}", grant.bytes());
                if grant.bytes() == want {
                    break grant;
                }
                drop(grant);
                assert!(!late(), "never granted {want} bytes");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let peer = pool.acquire(1, 0, &|| false).unwrap();
        let small = pool.plan_grant(1, 3, 16, &|| false).unwrap();
        assert_eq!(small.bytes(), 2 * TOKEN_BYTES);
        drop(small);
        let plan = size(2, 3, 2);
        assert!(pool.acquire(1, 0, &|| true).is_err());
        drop(plan);
        drop(peer);
        let wide = size(2, 3, 3);
        assert_eq!(wide.bytes(), 3 * TOKEN_BYTES);
    }

    /// What a hosted cargo lane borrows: its share from what is free now
    /// beyond the reserve, at once, or nothing rather than a wait.
    #[test]
    fn a_spare_borrow_takes_what_is_free_and_never_waits() {
        let temp = crate::test_temp::TempDir::new("td-spare-memory").unwrap();
        let budget = HostBudget {
            work_bytes: 6 * TOKEN_BYTES,
            reserve_bytes: 0,
            token_count: 6,
            base_tokens: 1,
            gate_tokens: 2,
        };
        let pool = TokenPool::create(&temp, &budget).unwrap();
        // A sibling test's forked child can hold copies of this pool's
        // locks, the admission lock's included, until it execs or exits
        // (`contain_pid_namespace`'s waiter, in this binary, never execs).
        // So every expected grant, and every refusal probe's wait for the
        // admission lock, has its own minute; `admit` never waits for
        // tokens, so a refusal is still immediate.
        let within = || {
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            move || std::time::Instant::now() > deadline
        };
        let mine = pool.acquire(1, 2, &within()).unwrap();
        // Six, less the request's one and a base and gate grant reserved,
        // leave two: a lane of two is lent, then nothing more, and a lane
        // of three is refused whole.
        let lend = |tokens: usize, reserve: usize| {
            let late = within();
            loop {
                if let Some(permit) = pool.admit(tokens, tokens, reserve, &late).unwrap() {
                    break permit;
                }
                assert!(!late(), "{tokens} token(s) were never lent");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let spare = lend(2, 3);
        assert_eq!(spare.bytes(), 2 * TOKEN_BYTES);
        assert!(pool.admit(1, 1, 3, &within()).unwrap().is_none());
        drop(spare);
        assert!(pool.admit(3, 3, 3, &within()).unwrap().is_none());
        let spare = pool.acquire(2, 3, &within()).unwrap();
        assert!(
            pool.admit(4, 4, 3, &|| true).is_err(),
            "more than the pool can lend"
        );
        // The reserve still admits another worktree's request and its gate.
        let other = pool.acquire(1, 2, &within()).unwrap();
        let gate = pool.acquire(2, 0, &within()).unwrap();
        drop((gate, other, spare, mine));
        let freed = pool.acquire(4, 2, &within()).unwrap();
        assert_eq!(freed.bytes(), 4 * TOKEN_BYTES);
    }

    #[test]
    fn token_grants_share_one_pool_and_keep_the_reserved_width_free() {
        let _dir_cleanup = crate::test_temp::TempDir::new("td-check-memory-tokens").unwrap();
        let dir = _dir_cleanup.join("fixture");
        let _ = std::fs::remove_dir_all(&dir);
        let budget = HostBudget {
            work_bytes: 3 * TOKEN_BYTES,
            reserve_bytes: 0,
            token_count: 3,
            base_tokens: 1,
            gate_tokens: 2,
        };
        let pool = TokenPool::create(&dir, &budget).unwrap();
        let admission = OpenOptions::new()
            .append(true)
            .open(dir.join(ADMISSION_LOCK))
            .unwrap();
        crate::sys::flock_exclusive(admission.as_raw_fd()).unwrap();
        let serialized = pool.acquire(1, 2, &|| true).unwrap_err();
        assert!(serialized.contains("cancelled"));
        drop(admission);
        let base = pool.acquire(1, 2, &|| false).unwrap();
        assert_eq!(base.bytes(), TOKEN_BYTES);
        let gate = pool.acquire(2, 0, &|| false).unwrap();
        assert_eq!(gate.bytes(), 2 * TOKEN_BYTES);
        let blocked = pool.acquire(1, 0, &|| true).unwrap_err();
        assert!(blocked.contains("cancelled"));
        drop(gate);
        drop(base);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
