# S24 Ultra Wi-Fi during a download

## Measurement

Run `oneios-tool phone wifi lan --phone-listen` as described in the
[LAN test](boot42-lan.md). The receiving program and Linux TCP stack are
identical in One UI and in a native session. ADB controls the test. The
64 MiB payload traverses the LAN. Both the Linux sender and the phone used
channel 44, sharing airtime for the two hops. Internet speed tests on
the phone use one wireless hop, so the two rates are separate measurements.

| Session | Elapsed | Mbps | Sender retransmissions | TCP timeouts |
| --- | ---: | ---: | ---: | ---: |
| Boot 43 | 37.02 s | 14.50 | 1,755 | 17 |
| One UI after Boot 43 | 1.98 s | 271.15 | 0 | 0 |
| One UI repeat | 2.92 s | 183.86 | 21 | 0 |

On December 14, 2026 the S24 Ultra reported 5220 MHz and an 866 Mbps receive
link. Boot 43's longest blocked write took 4.22 s. The sender recorded
11.324 s of RTO recovery and no receive-window or send-buffer limitation.
Mobile Safari separately displayed 15 Mbps on Fast.com. The local test
reproduces severe stalls without WebKit, DNS or a remote speed-test server.

## Boot 44 and the radio lifetime

Boot 44 tested longer home-channel windows during sustained traffic.
Retunes fell to 64 over 251.66 s in simulation. On the phone the first
local download before peer discovery reached 122.85 Mbps, with no timeouts.
The same download while Wonder held a wildcard registration fell to
7.35 Mbps with 35 timeouts. See the [Wonder transport evidence](boot44-wonder.md).
We dropped the experimental schedule. The default uses the
[prior channel plan](boot42-awdl.md) while searching.

On a native SM-S928, a passive wildcard subscription on a shared legal
5 GHz social channel can now release Wonder after a full 24-sequence
survey (25.17 s), or earlier when the station starts transferring data.
The netdev counters are sampled at existing sequence boundaries. The
Apple80211 client keeps its subscription and receives the real inactive
state. After at most four survey intervals the worker retries acquisition
through its existing poll deadline. Roaming, a named registration, a
service request, explicit activation or a TAP packet can resume sooner.
Failed acquisition keeps the status inactive. Wi-Fi power-off, explicit
off and unregister cancel the pending survey. Peers, queued data, active
transfers to peers and fixed plans stay on the normal path.

The tradeoff is that an idle listener can take up to about 101 seconds
longer to notice an unsolicited peer when no local service is active.
Keep the previous `bin/xnuhost` for rollback. Test both LAN throughput
and real peer discovery after updating. The phone does not have to run a
new firmware-preparation pass for this change.

The native mock radio failed the new release assertion before the change.
The ASan and UBSan run then covered a full 384-indication sweep, timed
restart, failed restart, explicit off and unregister, peer registration,
an AirDrop browse, TAP traffic and a channel change.

## Boot 45 on SM-S928

The integrated build selected channel 44 automatically. The first active
Wonder interval lasted 6.26 s, including radio shutdown. The next ended
after 0.92 s. A scheduled idle survey then reopened at 340809.551 and
closed at 340835.512 with 653 action frames sent, 64 retunes, no data,
no received peer frames and no reported errors. A subsequent wake opened
the interface again. See [vendor command handling](boot44-wonder.md).

Two separate Fast.com runs in Mobile Safari each ended at **440 Mbps**.
During the second transfer the station received 494,890,997 bytes in
9.92 seconds (399 Mbps including all traffic on wlan0). The station
stayed on 5220 MHz with an 866 Mbps receive link. The two Safari screens
and station snapshots are private session evidence.

| Boot 45 local download | Mbps | Sender retransmissions | TCP timeouts |
| --- | ---: | ---: | ---: |
| One UI before takeover | 201.83 | 0 | 0 |
| Native, after radio release | 249.71 | 0 | 0 |
| Native, following a survey | 240.75 | 0 | 0 |
| Native, triggered by a scheduled radio open | 220.93 | 0 | 0 |

The last transfer began at a real Wonder open. The radio closed
1.94 seconds after opening, within the 2.43 second transfer. The sender
finished with no unsent bytes or unacknowledged segments. The logs are
`oneui-a.log`, `lan-clear.log`, `lan-restart.log` and `lan-reopening.log`
under the private Boot 45 capture. Exclude runs that overlap the browser.
This tests the previous failure condition. The integrated session also
included guest socket and resolver work, so the browser results alone
cannot isolate the effect of any one change. Discovery with an actual
peer still needs a device test. Neither benchmark used a TV or an
AirPlay connection.
