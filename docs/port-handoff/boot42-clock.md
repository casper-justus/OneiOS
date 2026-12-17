# Real local clocks on native iPhone

The [Boot 42 trace](airplay-ptp.md) separated network activation from
buffered playback. Activation over the LAN completed in 1.855 seconds.
The subsequent media process exhausted nine clock-manager lookups.
The same runtime mapped both Mach clocks to the same port. It also
reused a boot identifier and reported an inconsistent epoch to the
shared page and sysctl callers. Those defects affected both media
timing and the attribution of log records to a boot.

## Clock sources

The [comm page](../../runtime/ikernel/src/commpage.rs) derives the 24 MHz
guest counter from the ARM counter and the host frequency. The kernel
takes a wall-clock sample bracketed by two counter reads, selects the
tightest bracket, and initializes one epoch and one new boot identifier
before forking. Direct reads and the kernel path share their origin.
Calendar reads follow the host real-time clock. System-clock reads use
elapsed ticks, with 125/3 nanoseconds per guest tick.

The two Mach clock services now have distinct ports. Absolute waits
use the remaining interval and round up to avoid an early return.
Timer registration validates the requested units and deadline before
replacing a timer. Absolute wall deadlines are translated at registration.
See [XNU timer validation](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/kern_event.c#L1316-L1487).

The [local TimeSync provider](../../runtime/ikernel/src/iokit/time_sync.rs)
exposes the clock manager and its base and translation clocks. Both
convert the same real counter. They report no external synchronization.
Unsupported network clock operations return an error. The implementation
does not make up a grandmaster, assert peer lock or change Apple binaries.

## Verification on the S24 Ultra

The [clockcheck fixture](clockcheck.md) failed on the old Mach ports and
passed three times before Boot 43. The new live trace had a unique session
and a boot epoch within the launch interval. The media clock notification
found one manager. Boot 44 and Boot 45 stopped-root checks measured
10,102 and 10,081 µs for a requested 10,000 µs, each with zero reported
boot gap.

YouTube Music in Safari played through the local speakers on Boot 43.
Between 910.3 and 990.3 seconds of the audio session, the played count
advanced by 3,838,016 frames. Left and right samples differed. There were
no new underruns, drops or sample slips in that interval. Receiver
activation, remote playback and clock synchronization with a peer
remain separate tests.
