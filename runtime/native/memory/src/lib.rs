// SPDX-License-Identifier: MIT
//! Pure admission and pressure policy for a future native guest runtime.
//! This crate reads or mutates no live cgroups and never signals a process.
#![forbid(unsafe_code)]

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidValue,
    AmbiguousAvailability,
    MissingController,
    MissingAncestorSnapshot,
    InsufficientHeadroom,
    ReadbackMismatch,
    ChildNotEmpty,
}

fn bytes(value: &str) -> Result<u64, Error> {
    let value = value.trim();
    if value.is_empty() || !value.as_bytes().iter().all(u8::is_ascii_digit) {
        return Err(Error::InvalidValue);
    }
    value.parse().map_err(|_| Error::InvalidValue)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Limit {
    Max,
    Bytes(u64),
}

impl Limit {
    pub fn parse(value: &str) -> Result<Self, Error> {
        match value.trim() {
            "max" => Ok(Self::Max),
            value => bytes(value).map(Self::Bytes),
        }
    }
}

/// A unique, valid Linux MemTotal/MemAvailable pair, in bytes.
/// MemFree, cached RAM and swap are never used as substitutes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostAvailable(u64);

impl HostAvailable {
    pub fn parse_meminfo(input: &str) -> Result<Self, Error> {
        let mut total = None;
        let mut available = None;
        for line in input.lines() {
            let Some((key, rest)) = line.split_once(':') else { continue };
            let dst = match key {
                "MemTotal" => &mut total,
                "MemAvailable" => &mut available,
                _ => continue,
            };
            let mut fields = rest.split_whitespace();
            let value = fields.next().ok_or(Error::AmbiguousAvailability)?;
            if dst.is_some() || fields.next() != Some("kB") || fields.next().is_some() {
                return Err(Error::AmbiguousAvailability);
            }
            *dst = Some(bytes(value)?.checked_mul(1024).ok_or(Error::InvalidValue)?);
        }
        match (total, available) {
            (Some(total), Some(available)) if total != 0 && available <= total => Ok(Self(available)),
            _ => Err(Error::AmbiguousAvailability),
        }
    }
}

/// One verified cgroup v2 ancestor (excluding the root with no memory files).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ancestor {
    current: u64,
    high: Limit,
    max: Limit,
}

impl Ancestor {
    pub fn parse(current: &str, high: &str, max: &str) -> Result<Self, Error> {
        Ok(Self { current: bytes(current)?, high: Limit::parse(high)?, max: Limit::parse(max)? })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Evidence<'a> {
    pub host: HostAvailable,
    /// None means discovery did not establish a complete hierarchy. An empty
    /// known hierarchy is valid only for a direct child of the cgroup v2 root.
    pub complete_ancestors: Option<&'a [Ancestor]>,
    pub memory_enabled_for_child: bool,
    /// Both memory.swap.max and memory.swap.current are supported and readable.
    pub swap_accounting: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemoryLimit {
    /// Allow all of the capacity left after keeping the configured allowances.
    Maximum,
    /// An explicitly configured child limit. Admission fails if it cannot fit.
    Exact(u64),
}

/// All sizes must be multiples of the host page size. The supervisor must
/// supply the configured recovery reserve and account for future host charges
/// outside the child's cgroup.
#[derive(Clone, Copy, Debug)]
pub struct Request {
    pub page_size: u64,
    pub limit: MemoryLimit,
    pub minimum: u64,
    pub recovery_reserve: u64,
    /// Future charges outside the child, including OneiOS host services as applicable.
    /// Omit memory already charged when the capacity snapshot was taken.
    pub host_overhead: u64,
    /// Start guest reclaim this far below the hard ceiling.
    /// This does not reduce the available memory.
    pub pressure_margin: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Plan {
    reclaim_at: u64,
    max: u64,
    recovery_reserve: u64,
}

/// Readbacks for a single cgroup owned exclusively by the session supervisor.
/// Every field comes from the named cgroup v2 file.
#[derive(Clone, Copy, Debug)]
pub struct ChildReadback<'a> {
    pub memory_min: &'a str,
    pub memory_high: &'a str,
    pub memory_max: &'a str,
    pub memory_current: &'a str,
    pub memory_swap_max: &'a str,
    pub memory_swap_current: &'a str,
    pub cgroup_events: &'a str,
}

fn populated(events: &str) -> Result<bool, Error> {
    let mut populated = None;
    for line in events.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() != Some("populated") {
            continue;
        }
        let value = match fields.next() {
            Some("0") => false,
            Some("1") => true,
            _ => return Err(Error::InvalidValue),
        };
        if fields.next().is_some() || populated.replace(value).is_some() {
            return Err(Error::InvalidValue);
        }
    }
    populated.ok_or(Error::InvalidValue)
}

impl Plan {
    pub fn memory_min(self) -> u64 {
        0
    }

    pub fn memory_high(self) -> Limit {
        Limit::Max
    }
    pub fn memory_max(self) -> u64 {
        self.max
    }
    pub fn swap_max(self) -> u64 {
        0
    }

    pub fn reclaim_threshold(self) -> u64 {
        self.reclaim_at
    }

    /// Verify the limits on a fresh child before admitting the bootstrap. A
    /// group can be unpopulated and still carry charges from an earlier run.
    /// Exclusive ownership is required through bootstrap attachment because
    /// cgroup files are read separately.
    pub fn validate_empty_child(self, child: ChildReadback<'_>) -> Result<(), Error> {
        if Limit::parse(child.memory_min)? != Limit::Bytes(self.memory_min())
            || Limit::parse(child.memory_high)? != self.memory_high()
            || Limit::parse(child.memory_max)? != Limit::Bytes(self.max)
            || Limit::parse(child.memory_swap_max)? != Limit::Bytes(self.swap_max())
            || bytes(child.memory_swap_current)? != 0
        {
            return Err(Error::ReadbackMismatch);
        }
        if populated(child.cgroup_events)? || bytes(child.memory_current)? != 0 {
            return Err(Error::ChildNotEmpty);
        }
        Ok(())
    }
}

/// Budget an initially empty child from a fresh host and complete ancestor
/// snapshot. Linux charges pages as the session's tasks and drivers use them.
pub fn plan(request: Request, evidence: Evidence<'_>) -> Result<Plan, Error> {
    if !evidence.memory_enabled_for_child || !evidence.swap_accounting {
        return Err(Error::MissingController);
    }
    let ancestors = evidence.complete_ancestors.ok_or(Error::MissingAncestorSnapshot)?;
    let page = request.page_size;
    if !page.is_power_of_two()
        || [request.minimum, request.recovery_reserve, request.pressure_margin]
            .into_iter()
            .any(|value| value == 0 || value % page != 0)
        || !request.host_overhead.is_multiple_of(page)
        || matches!(request.limit, MemoryLimit::Exact(size) if size < request.minimum || !size.is_multiple_of(page))
    {
        return Err(Error::InvalidValue);
    }
    let mut capacity = evidence.host.0.checked_sub(request.recovery_reserve).ok_or(Error::InsufficientHeadroom)?;
    for ancestor in ancestors {
        for limit in [ancestor.max, ancestor.high] {
            if let Limit::Bytes(limit) = limit {
                let free = limit.checked_sub(ancestor.current).ok_or(Error::InsufficientHeadroom)?;
                capacity = capacity.min(free);
            }
        }
    }
    let budget = capacity.checked_sub(request.host_overhead).ok_or(Error::InsufficientHeadroom)?;
    let available = budget - budget % page;
    let max = match request.limit {
        MemoryLimit::Maximum => available,
        MemoryLimit::Exact(size) => size,
    };
    if max < request.minimum || max > available || max <= request.pressure_margin {
        return Err(Error::InsufficientHeadroom);
    }
    Ok(Plan { max, reclaim_at: max - request.pressure_margin, recovery_reserve: request.recovery_reserve })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct TaskId {
    pub pid: u32,
    /// Kernel birth identity; the caller must revalidate this before acting.
    pub start_ticks: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum TaskKind {
    /// An unprotected, suspended guest app.
    Suspended,
    /// An unprotected background guest app.
    Background,
    Foreground,
    Critical,
    Recovery,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Candidate {
    pub id: TaskId,
    pub kind: TaskKind,
    /// True only for a task whose membership was verified in this guest.
    pub in_guest: bool,
    pub protected: bool,
    /// Best-effort estimate of private reclaimable charges outside the wired
    /// pool, not total RSS or views of pool pages.
    pub private_bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    WithinBudget,
    ReclaimOne(TaskId),
    NoEligibleVictim,
    /// Ask the existing recovery owner to return to the host. Never kill
    /// critical/protected/host tasks to make the memory budget appear to fit.
    ReturnToHost,
}

/// Choose at most one victim per fresh pressure observation, preferring
/// suspended apps and then more private bytes. Re-read pressure and confirm
/// identity and membership before execution; this is not an OOM guarantee.
pub fn pressure(
    plan: Plan,
    current: u64,
    swap_current: u64,
    host: HostAvailable,
    candidates: &[Candidate],
) -> Decision {
    if swap_current != 0 || host.0 < plan.recovery_reserve || current >= plan.max {
        return Decision::ReturnToHost;
    }
    if current <= plan.reclaim_at {
        return Decision::WithinBudget;
    }
    candidates
        .iter()
        .filter(|candidate| {
            candidate.in_guest
                && !candidate.protected
                && candidate.id.pid > 1
                && candidate.id.start_ticks != 0
                && candidate.private_bytes != 0
                && matches!(candidate.kind, TaskKind::Suspended | TaskKind::Background)
        })
        .min_by_key(|candidate| (candidate.kind, core::cmp::Reverse(candidate.private_bytes), candidate.id))
        .map(|candidate| Decision::ReclaimOne(candidate.id))
        .unwrap_or(Decision::NoEligibleVictim)
}

#[cfg(test)]
mod tests;
