# Native guest memory policy

ikernel processes use normal Linux mappings. Linux charges pages to the session
as they are used and reclaims them normally. The native session starts without
a preallocated RAM pool or a protected minimum.

The supervisor reads fresh `MemAvailable` and the limits and current charges
of the complete non-root cgroup ancestry. Maximum mode permits the tightest
available capacity after keeping the configured One UI reserve and future
host-service overhead. An explicit aligned child ceiling is accepted exactly
when it fits. The kernel's hard ceiling is `memory.max`. The lower reclaim
threshold is advisory and carries no separate kernel throttle.

Before giving the bootstrap control, the supervisor sets `memory.swap.max=0`
on an exclusive child cgroup, verifies all limit readbacks and checks that
the child has no occupants or stale memory and swap charges. Guest processes
must join before allocating guest memory. Verify zero swap, memory accounting,
effective CPU affinity, and a normal and failed return on the phone.

During a session, the policy requests orderly return if memory usage reaches
the hard ceiling, the guest has swap charges, or the host loses its recovery
reserve. Earlier pressure can suggest reclaiming one suspended or background
app. Revalidate birth identity and guest membership before acting, then
observe pressure again before choosing another task.

This crate computes policy and validates evidence. It writes no cgroup files
and sends no process signals. Run `cargo test --locked --offline` here.
