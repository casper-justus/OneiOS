//! One PC-to-wlan0 TCP download. ADB carries only control and numeric results.
//! No target option, saved payload or firewall change. The optional phone
//! listener is a single foreground nc with an explicit random port.
//! Receiver timing starts at the first payload byte. See docs/port-handoff/boot42-lan.md.

mod tcp;

use crate::adb::Adb;
use anyhow::{anyhow, ensure, Context, Result};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const BYTES: usize = 64 * 1024 * 1024;
const ACCEPT: Duration = Duration::from_secs(8);
// 64 MiB takes about 179 seconds at 3 Mbps.
const TRANSFER: Duration = Duration::from_secs(200);
const ADDRESS: &str = r#"
set -o pipefail
/system/bin/toybox timeout -k 1 4 /system/bin/ip -4 addr show dev wlan0 2>/dev/null |
    awk '$1=="inet" {print $2}'
"#;

fn phone_address(output: &str) -> Result<(Ipv4Addr, u32)> {
    let invalid = || anyhow!("expected a single private IPv4 address and prefix on wlan0");
    let mut fields = output.split_ascii_whitespace();
    let (ip, prefix) = fields.next().and_then(|s| s.split_once('/')).ok_or_else(invalid)?;
    let ip: Ipv4Addr = ip.parse().map_err(|_| invalid())?;
    let prefix: u32 = prefix.parse().map_err(|_| invalid())?;
    ensure!(fields.next().is_none() && unicast(ip, prefix), invalid());
    Ok((ip, prefix))
}

fn unicast(ip: Ipv4Addr, prefix: u32) -> bool {
    let private_prefix = match ip.octets() {
        [10, ..] => 8,
        [172, 16..=31, ..] => 12,
        [192, 168, ..] => 16,
        _ => return false,
    };
    if !(private_prefix..=30).contains(&prefix) {
        return false;
    }
    let mask = u32::MAX >> prefix;
    let host = u32::from(ip) & mask;
    host != 0 && host != mask
}

fn same_subnet(a: Ipv4Addr, b: Ipv4Addr, prefix: u32) -> bool {
    a != b && unicast(a, prefix) && unicast(b, prefix) && (u32::from(a) ^ u32::from(b)) >> (32 - prefix) == 0
}

// Check the PC's own connected network as well. The phone's prefix alone
// could be broader than the PC's, or a tunnel could select a private source.
fn directly_connected(host: Ipv4Addr, phone: Ipv4Addr) -> Result<bool> {
    let mut list = std::ptr::null_mut();
    // SAFETY: list receives an OS-owned linked list, released below. Only
    // dereference non-null IPv4 socket addresses while that list is live.
    unsafe {
        ensure!(libc::getifaddrs(&mut list) == 0, "cannot inspect local interface prefixes");
        let mut next = list;
        let mut found = false;
        while let Some(ifa) = next.as_ref() {
            next = ifa.ifa_next;
            let flags = ifa.ifa_flags as libc::c_int;
            if flags & libc::IFF_UP == 0
                || flags & libc::IFF_BROADCAST == 0
                || flags & (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) != 0
            {
                continue;
            }
            let ipv4 = |addr: *const libc::sockaddr| {
                if !addr.is_null() && (*addr).sa_family as libc::c_int == libc::AF_INET {
                    Some(Ipv4Addr::from((*addr.cast::<libc::sockaddr_in>()).sin_addr.s_addr.to_ne_bytes()))
                } else {
                    None
                }
            };
            if ipv4(ifa.ifa_addr) != Some(host) {
                continue;
            }
            if let Some(mask) = ipv4(ifa.ifa_netmask).map(u32::from) {
                let prefix = mask.leading_ones();
                if mask.count_ones() == prefix && same_subnet(host, phone, prefix) {
                    found = true;
                    break;
                }
            }
        }
        libc::freeifaddrs(list);
        Ok(found)
    }
}

fn source_address(phone: Ipv4Addr, prefix: u32) -> Result<Ipv4Addr> {
    // UDP connect selects a source locally. No datagram is sent.
    let route = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    route.connect((phone, 9)).context("no route to wlan0")?;
    let IpAddr::V4(host) = route.local_addr()?.ip() else {
        return Err(anyhow!("no IPv4 source for wlan0"));
    };
    ensure!(
        same_subnet(host, phone, prefix) && directly_connected(host, phone)?,
        "PC and wlan0 must share a directly connected private IPv4 subnet"
    );
    Ok(host)
}

fn route_check(host: Ipv4Addr, phone: Ipv4Addr) -> String {
    format!(
        r#"
set -eo pipefail
/system/bin/toybox timeout -k 1 3 /system/bin/ip -4 route get {host} 2>/dev/null |
    awk '$1=="{host}" {{
        for (i=2; i<NF; i++) {{
            if ($i=="dev" && $(i+1)=="wlan0") wifi=1
            if ($i=="src" && $(i+1)=="{phone}") src=1
            if ($i=="via") gateway=1
        }}
    }} END {{ exit !(wifi && src && !gateway) }}' || exit 1
"#
    )
}

// Block for one payload byte before starting the receiver stopwatch. Both
// readers count bytes, with no binary data in a shell variable. The wider
// setup window still bounds the PC's writes, including a slow first packet.
const COUNT: &str = r#"
    first=$(/system/bin/toybox dd bs=1 count=1 2>/dev/null | /system/bin/toybox wc -c)
    [ "$first" -eq 1 ] || exit 1
    read -r start rest </proc/uptime
    count=$(/system/bin/toybox wc -c)
    read -r end rest </proc/uptime
    printf '%s %s %s %s\n' "$((count + first))" "$setup" "$start" "$end"
"#;

fn client_script(host: Ipv4Addr, phone: Ipv4Addr, port: u16) -> String {
    format!(
        r#"{route}
read -r setup rest </proc/uptime
/system/bin/toybox timeout -k 1 {seconds} /system/bin/toybox nc -s {phone} -w 5 {host} {port} </dev/null 2>/dev/null | {{
{COUNT}
}}
"#,
        route = route_check(host, phone),
        seconds = TRANSFER.as_secs()
    )
}

struct Handshake {
    port: u16,
    phone_marker: String,
    pc_marker: String,
}

impl Handshake {
    fn new() -> Result<Self> {
        let mut random = [0u8; 34];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
        let hex = |bytes: &[u8]| format!("{:032x}", u128::from_ne_bytes(bytes.try_into().unwrap()));
        Ok(Self {
            port: u16::from_ne_bytes([random[0], random[1]]) | 0xc000,
            phone_marker: hex(&random[2..18]),
            pc_marker: hex(&random[18..]),
        })
    }

    fn script(&self, host: Ipv4Addr, phone: Ipv4Addr) -> String {
        // No command argument to nc. Explicit -p prevents toybox from detaching.
        // fd 3 and fd 4 are the bounded control channel through adb. The
        // supervising shell owns $!, closes its copy of the data pipe, and
        // tears down that child on EOF, invalid control or an expired read.
        format!(
            r#"{{
set -eo pipefail
exec 3>&1 4<&0
{{
    /system/bin/toybox nc -4 -n -l -s {phone} -p {port} -w 8 -W 8 -q 205 3>&- 4<&- 2>/dev/null <<'ONEIOS' &
{server}
ONEIOS
    listener=$!
    cleanup() {{
        kill -KILL "$listener" 2>/dev/null || :
        wait "$listener" 2>/dev/null || :
    }}
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM
    exec 1>&-
    # A roam or secondary address between discovery and setup invalidates
    # the original endpoint. Confirm the live interface before reporting it.
    /system/bin/toybox timeout -k 1 3 /system/bin/ip -4 addr show dev wlan0 2>/dev/null |
        awk '$1=="inet" {{n++; split($2,a,"/"); if (a[1]=="{phone}") ok=1}} END {{exit !(n==1 && ok)}}' || exit 1
    printf 'started\n' >&3
    read -r -t 8 control <&4 && [ "$control" = check ] || exit 1
    # Verify the route after starting the one-shot listener. Its reply and
    # the exact local socket must both match before the PC may connect.
{route}
    kill -0 "$listener" 2>/dev/null || exit 1
    awk '$2=="{local}" && $4=="0A" {{ n++ }} END {{exit n!=1}}' /proc/net/tcp || exit 1
    printf 'ready\n' >&3
    read -r -t 8 control <&4 && [ "$control" = send ] || exit 1
    # nc exits on TCP EOF. On Android mksh its SIGCHLD interrupts a timed
    # read for a final control message even after a complete download.
    # Reap nc directly, preserving its exit status. -W and -q still bound it.
    status=0
    wait "$listener" || status=$?
    trap - EXIT HUP INT TERM
    exit "$status"
}} | {{
    token=$(/system/bin/toybox timeout -k 1 16 /system/bin/toybox dd bs=1 count=32 2>/dev/null)
    [ "$token" = "{client}" ] || exit 1
    awk '$2=="{local}" && index($3,"{remote}:")==1 && ($4=="01" || $4=="04" || $4=="05") {{ n++ }} END {{exit n!=1}}' /proc/net/tcp || exit 1
    read -r setup rest </proc/uptime
    printf 'accepted\n' >&3
    {{
{COUNT}
    }} >&3
}}
exit $?
}}
"#,
            route = route_check(host, phone),
            server = self.phone_marker,
            client = self.pc_marker,
            port = self.port,
            local = format_args!("{:08X}:{:04X}", u32::from_le_bytes(phone.octets()), self.port),
            remote = format_args!("{:08X}", u32::from_le_bytes(host.octets())),
        )
    }

    fn authenticate(&self, stream: &mut TcpStream, deadline: Instant) -> Result<()> {
        let mut marker = [0; 33];
        let mut pending = &mut marker[..];
        while !pending.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(!remaining.is_zero(), "phone listener handshake timed out");
            stream.set_read_timeout(Some(remaining))?;
            let n = stream.read(pending)?;
            ensure!(n != 0, "phone listener closed before authentication");
            pending = &mut pending[n..];
        }
        ensure!(marker[32] == b'\n' && &marker[..32] == self.phone_marker.as_bytes(), "unexpected LAN listener");
        stream.set_write_timeout(Some(deadline.saturating_duration_since(Instant::now())))?;
        stream.write_all(self.pc_marker.as_bytes())?;
        Ok(())
    }
}

struct Sent {
    stream: TcpStream,
    start: Instant,
    deadline: Instant,
    enqueued: Duration,
    slowest_write: Duration,
    tcp: tcp::Samples,
}

fn send_once(listener: TcpListener, expected: Ipv4Addr, accept: Duration, transfer: Duration) -> Result<Sent> {
    listener.set_nonblocking(true)?;
    let mut pending = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one live listener and one writable pollfd. Wait for readiness
    // once, then use a nonblocking accept so stale readiness cannot hang us.
    let ready = unsafe { libc::poll(&mut pending, 1, accept.as_millis().try_into()?) };
    ensure!(
        ready == 1 && pending.revents & libc::POLLIN != 0,
        "wlan0 did not connect in time. Check the direct route, firewall and access-point isolation"
    );
    let (stream, peer) = listener.accept().context("accepting the wlan0 connection")?;
    drop(listener);
    ensure!(peer.ip() == IpAddr::V4(expected), "unexpected peer on the LAN test port");
    stream.set_nonblocking(false)?;
    send_payload(stream, transfer)
}

fn send_payload(mut stream: TcpStream, transfer: Duration) -> Result<Sent> {
    let zeros = vec![0u8; 128 * 1024];
    let mut remaining = BYTES;
    let mut tcp = tcp::Samples::start(&stream);
    let mut slowest_write = Duration::ZERO;
    let start = Instant::now();
    let deadline = start + transfer;
    let mut last = start;
    while remaining != 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        ensure!(!left.is_zero(), "LAN download exceeded its deadline");
        stream.set_write_timeout(Some(left))?;
        let before = Instant::now();
        let written = stream.write(&zeros[..remaining.min(zeros.len())]).context("sending the LAN download")?;
        last = Instant::now();
        slowest_write = slowest_write.max(last - before);
        ensure!(written != 0, "wlan0 stopped receiving the LAN download");
        remaining -= written;
        tcp.wrote(&stream);
    }
    // shutdown orders FIN after the queued data. Only the exact byte count
    // from the reader proves delivery. Keep this socket for that final sample.
    stream.shutdown(Shutdown::Write)?;
    ensure!(Instant::now() <= deadline, "LAN download exceeded its deadline");
    Ok(Sent { stream, start, deadline, enqueued: last - start, slowest_write, tcp })
}

fn uptime_ticks(value: &str) -> Option<u64> {
    let (seconds, hundredths) = value.split_once('.')?;
    if hundredths.len() != 2 || !seconds.bytes().chain(hundredths.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    seconds.parse::<u64>().ok()?.checked_mul(100)?.checked_add(hundredths.parse().ok()?)
}

fn receiver_times(report: &[u8], sent: Duration, reported: Duration) -> Result<(Duration, Duration)> {
    let invalid = || anyhow!("missing or invalid LAN byte count or receiver time");
    let mut fields = std::str::from_utf8(report).map_err(|_| invalid())?.split_ascii_whitespace();
    let count: usize = fields.next().ok_or_else(invalid)?.parse().map_err(|_| invalid())?;
    ensure!(count == BYTES, "phone did not receive exactly 64 MiB");
    let setup = fields.next().and_then(uptime_ticks).ok_or_else(invalid)?;
    let start = fields.next().and_then(uptime_ticks).ok_or_else(invalid)?;
    let end = fields.next().and_then(uptime_ticks).ok_or_else(invalid)?;
    ensure!(
        fields.next().is_none() && setup <= start && start < end && end - setup <= TRANSFER.as_secs() * 100,
        invalid()
    );
    let prelude = Duration::from_millis((start - setup) * 10);
    let active = Duration::from_millis((end - start) * 10);
    // /proc/uptime resolves centiseconds. The outer phone window includes
    // all writes, and PC start through receipt includes the inner window.
    let slop = Duration::from_millis(20);
    ensure!(prelude + active + slop >= sent && active <= reported + slop, invalid());
    Ok((prelude, active))
}

impl Sent {
    fn summary(&self, report: &[u8]) -> Result<String> {
        let reported = self.start.elapsed();
        let (prelude, active) = receiver_times(report, self.enqueued, reported)?;
        let elapsed = active.as_secs_f64();
        let mbps = BYTES as f64 * 8.0 / 1_000_000.0 / elapsed;
        let mut summary = format!(
            "LAN PC to wlan0 64 MiB in {elapsed:.2} s ({mbps:.2} Mbps)\n\
             LAN timing setup_to_first_ms={} enqueue_us={} max_write_us={} enqueue_to_report_us={}",
            prelude.as_millis(),
            self.enqueued.as_micros(),
            self.slowest_write.as_micros(),
            (reported - self.enqueued).as_micros()
        );
        if let Some(stats) = self.tcp.after_receipt(&self.stream) {
            summary.push('\n');
            summary.push_str(&stats);
        }
        Ok(summary)
    }
}

enum Listener {
    Pc(TcpListener),
    Phone(Handshake),
}

type Reports = mpsc::Receiver<std::io::Result<String>>;

fn receive(rx: &Reports, deadline: Instant) -> Result<String> {
    let line = rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .context("wlan0 control channel closed or timed out")??;
    ensure!(line.len() < 128, "unexpected output from the wlan0 test");
    Ok(line)
}

fn connect_once(
    check: &Handshake,
    host: Ipv4Addr,
    phone: Ipv4Addr,
    input: &mut impl Write,
    rx: &Reports,
) -> Result<TcpStream> {
    let deadline = Instant::now() + ACCEPT;
    ensure!(
        receive(rx, deadline).context("wlan0 listener did not start")? == "started",
        "wlan0 listener did not start"
    );
    input.write_all(b"check\n")?;
    ensure!(
        receive(rx, deadline).context("wlan0 route or local bind check failed")? == "ready",
        "wlan0 listener could not confirm its local bind"
    );
    let mut stream =
        TcpStream::connect_timeout(&(phone, check.port).into(), deadline.saturating_duration_since(Instant::now()))?;
    ensure!(
        stream.local_addr()?.ip() == IpAddr::V4(host) && stream.peer_addr()?.ip() == IpAddr::V4(phone),
        "LAN route changed before transfer"
    );
    check.authenticate(&mut stream, deadline)?;
    ensure!(
        receive(rx, deadline).context("wlan0 peer or marker check failed")? == "accepted",
        "wlan0 rejected the LAN handshake"
    );
    input.write_all(b"send\n")?;
    Ok(stream)
}

pub(crate) fn run(adb: &Adb, phone_listen: bool) -> Result<()> {
    adb.need_root().map_err(|_| anyhow!("LAN download needs a root shell on the phone"))?;
    let address = adb.root(ADDRESS)?;
    ensure!(address.ok(), "could not read the wlan0 IPv4 address");
    let (phone, prefix) = phone_address(&address.out)?;
    let host = source_address(phone, prefix)?;
    let listener = if phone_listen {
        Listener::Phone(Handshake::new()?)
    } else {
        Listener::Pc(TcpListener::bind((host, 0)).context("binding the temporary LAN listener")?)
    };
    let script = match &listener {
        Listener::Phone(check) => check.script(host, phone),
        Listener::Pc(socket) => client_script(host, phone, socket.local_addr()?.port()),
    };

    // Same root script transport as Adb::root, with a child handle so the
    // sender can also bound a stalled ADB connection and reap the client.
    let mut child = adb
        .adb()
        .arg("shell")
        .arg(adb.root_cmd("sh -s"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("starting the wlan0 test client")?;
    run_transfer(&mut child, &script, listener, host, phone)
}

fn run_transfer(
    child: &mut std::process::Child,
    script: &str,
    listener: Listener,
    host: Ipv4Addr,
    phone: Ipv4Addr,
) -> Result<()> {
    let result = (|| -> Result<String> {
        let mut input = child.stdin.take().expect("piped");
        input.write_all(script.as_bytes())?;
        let output = child.stdout.take().expect("piped").take(512);
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().spawn(move || {
            for line in BufReader::new(output).lines().take(4) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        })?;
        let sent = match listener {
            Listener::Pc(socket) => {
                drop(input);
                send_once(socket, phone, ACCEPT, TRANSFER)?
            }
            Listener::Phone(check) => {
                let stream = connect_once(&check, host, phone, &mut input, &rx)?;
                drop(input);
                send_payload(stream, TRANSFER)?
            }
        };
        let report = receive(&rx, sent.deadline + Duration::from_secs(3))?;
        sent.summary(report.as_bytes())
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let summary = result?;
    ensure!(status.success(), "wlan0 transfer verified but receiver cleanup failed ({status})");
    writeln!(std::io::stdout().lock(), "{summary}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;

    #[test]
    fn single_private_address_and_direct_prefix_only() {
        let (phone, prefix) = phone_address("192.168.37.130/24\r\n").unwrap();
        let host = Ipv4Addr::new(192, 168, 37, 17);
        assert!(same_subnet(host, phone, prefix));
        assert!(!same_subnet(host, phone, 25));
        assert!(!same_subnet(phone, phone, prefix));
        assert!(!same_subnet(host, Ipv4Addr::new(192, 168, 38, 17), prefix));
        assert!(phone_address("10.1.2.3/8").is_ok());
        assert!(phone_address("172.31.3.4/12").is_ok());
        for invalid in [
            "",
            "192.168.37.130/24\n192.168.37.131/24",
            "127.0.0.1/8",
            "198.51.100.1/24",
            "172.32.1.2/16",
            "10.1.2.3/0",
            "10.1.2.3/31",
            "10.1.2.3/32",
            "10.1.2.3/99",
            "192.168.37.0/24",
            "192.168.37.255/24",
            "192.168.37.42/24;echo",
            "fe80::1/64",
        ] {
            assert!(phone_address(invalid).is_err());
        }
    }

    #[test]
    fn exact_receiver_bytes_and_monotonic_times_required() {
        let duration = Duration::from_secs(1);
        let report = format!("  {BYTES} 323.77 323.87 324.87\r\n");
        assert_eq!(
            receiver_times(report.as_bytes(), duration, duration).unwrap(),
            (Duration::from_millis(100), duration)
        );
        assert!(receiver_times(report.as_bytes(), Duration::from_secs(3), Duration::from_secs(4)).is_err());
        assert!(receiver_times(report.as_bytes(), duration, Duration::from_millis(900)).is_err());
        assert!(receiver_times(b"2048 1.00 1.00 2.00", duration, duration).is_err());
        for bad in [
            "",
            "1 2",
            "0.00 0.00 0.00",
            "1.00 2.00 1.99",
            "2.00 1.00 2.00",
            "1.00 202.00 203.00",
            "NaN 2.00 3.00",
            "1.00 1.00 2.00 extra",
        ] {
            assert!(receiver_times(format!("{BYTES} {bad}").as_bytes(), duration, duration).is_err());
        }
    }

    #[test]
    fn receiver_separates_handshake_and_slow_first_packet() {
        // The first read can happen well into the PC's send interval.
        let body = Duration::from_millis(800);
        let slow = format!("{BYTES} 1.00 8.89 9.69");
        let fast = format!("{BYTES} 8.89 8.89 9.69");
        let sent = Duration::from_secs(1);
        let (setup, active) = receiver_times(slow.as_bytes(), sent, sent).unwrap();
        assert_eq!(setup, Duration::from_millis(7890));
        assert_eq!(active, body);
        assert_eq!(receiver_times(fast.as_bytes(), body, sent).unwrap(), (Duration::ZERO, body));
        assert!(receiver_times(fast.as_bytes(), sent, sent).is_err());
    }

    fn loopback() -> (TcpListener, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = TcpStream::connect_timeout(&listener.local_addr().unwrap(), ACCEPT).unwrap();
        client.set_read_timeout(Some(ACCEPT)).unwrap();
        (listener, client)
    }

    #[test]
    fn loopback_download_delivers_exactly_one_fixed_payload() {
        let (listener, mut client) = loopback();
        let reader = std::thread::spawn(move || std::io::copy(&mut client, &mut std::io::sink()).unwrap());
        let sent = send_once(listener, Ipv4Addr::LOCALHOST, ACCEPT, ACCEPT).unwrap();
        assert_eq!(reader.join().unwrap(), BYTES as u64);
        assert!(sent.enqueued >= sent.slowest_write && sent.slowest_write > Duration::ZERO);
        #[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
        {
            let line = sent.tcp.after_receipt(&sent.stream).unwrap();
            assert!(line.starts_with("LAN TCP retrans="));
            assert!(!line.contains("127.") && !line.contains(':'));
            if line.contains("queued_notsent_bytes=") {
                assert!(line.contains("final_notsent_bytes=0"));
            }
        }
    }

    #[test]
    fn unexpected_peer_receives_no_data() {
        let (listener, mut client) = loopback();
        let error = send_once(listener, Ipv4Addr::new(127, 0, 0, 2), ACCEPT, ACCEPT).err().unwrap();
        assert!(error.to_string().contains("unexpected peer"));
        assert_eq!(client.read(&mut [0u8; 1]).unwrap(), 0);
    }

    #[test]
    fn missing_and_stalled_clients_have_separate_deadlines() {
        let brief = Duration::from_millis(20);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        assert!(send_once(listener, Ipv4Addr::LOCALHOST, brief, ACCEPT).is_err());
        let (listener, _stalled) = loopback();
        assert!(send_once(listener, Ipv4Addr::LOCALHOST, ACCEPT, brief).is_err());
    }

    #[test]
    fn client_checks_direct_wifi_and_discards_payload() {
        let script = client_script(Ipv4Addr::new(10, 8, 7, 6), Ipv4Addr::new(10, 8, 7, 5), 61234);
        assert!(script.contains("wifi && src && !gateway"));
        assert!(script.contains("timeout -k 1 200"));
        assert!(script.contains("nc -s 10.8.7.5 -w 5 10.8.7.6 61234 </dev/null"));
        assert!(script.contains("toybox wc -c"));
    }

    #[test]
    fn android_route_guard_requires_matching_direct_source() {
        let host = Ipv4Addr::new(10, 8, 7, 6);
        let phone = Ipv4Addr::new(10, 8, 7, 5);
        let guard = route_check(host, phone).replace(
            &format!("/system/bin/toybox timeout -k 1 3 /system/bin/ip -4 route get {host} 2>/dev/null"),
            "printf '%s\\n' \"$1\"",
        );
        assert!(!guard.contains("/system/bin/"));
        let accepts = |line: &str| {
            std::process::Command::new("sh")
                .args(["-c", &format!("{}\nexit 0", guard.replace("set -eo pipefail", "")), "route", line])
                .status()
                .unwrap()
                .success()
        };
        assert!(accepts("10.8.7.6 dev wlan0 table 208 src 10.8.7.5 uid 0"));
        assert!(!accepts("10.8.7.6 via 10.8.7.1 dev wlan0 src 10.8.7.5"));
        assert!(!accepts("10.8.7.6 dev wlan0 src 10.8.7.4"));
        assert!(!accepts("10.8.7.6 dev tun0 src 10.8.7.5"));
        assert!(!accepts("10.8.7.4 dev wlan0 src 10.8.7.5"));
        assert!(!accepts(""));
    }

    #[test]
    fn wrong_listener_never_receives_a_marker_or_payload() {
        let (listener, mut client) = loopback();
        let (mut peer, _) = listener.accept().unwrap();
        peer.write_all(b"00000000000000000000000000000000\n").unwrap();
        let check = Handshake::new().unwrap();
        assert!(check.authenticate(&mut client, Instant::now() + ACCEPT).is_err());
        drop(client);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn phone_listener_is_one_shot_and_uses_independent_markers() {
        let check = Handshake::new().unwrap();
        assert!(check.port >= 49152);
        assert_ne!(check.phone_marker, check.pc_marker);
        let script = check.script(Ipv4Addr::new(10, 8, 7, 6), Ipv4Addr::new(10, 8, 7, 5));
        assert!(script.contains("nc -4 -n -l -s 10.8.7.5 -p "));
        assert!(script.contains("0507080A:"));
        assert!(script.contains("0607080A:"));
        assert!(script.contains("trap cleanup EXIT"));
        assert!(script.contains("read -r -t 8"));
        assert!(script.contains("wait \"$listener\" || status=$?"));
        assert!(!script.contains("= done ]"));
        assert!(script.contains("kill -KILL \"$listener\""));
        assert!(!script.contains(" -L "));
    }

    #[cfg(target_os = "linux")]
    fn loopback_commands(script: String) -> String {
        script
            .replace("/system/bin/ip -4 addr show dev wlan0", "ip -4 addr show dev lo")
            .replace(
                "/system/bin/ip -4 route get 127.0.0.1",
                "ip -4 route get 127.0.0.1 | awk '$1==\"local\"{print $2,\"dev wlan0 src\",$2}'",
            )
            .replace("/system/bin/toybox ", "")
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "optional Android-style shell integration with mksh and Ncat, loopback only"]
    fn loopback_pc_listener_mksh() {
        let ip = Ipv4Addr::LOCALHOST;
        let listener = TcpListener::bind((ip, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let script = loopback_commands(client_script(ip, ip, port)).replace(" nc -s ", " ncat -4 -n -s ");
        let mut child =
            std::process::Command::new("mksh").arg("-s").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        run_transfer(&mut child, &script, Listener::Pc(listener), ip, ip).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn loopback_script(check: &Handshake) -> String {
        let ip = Ipv4Addr::LOCALHOST;
        // A local pipe can deliver "check" before Ncat finishes launching.
        // Wait for its bind event on a private fd, then run all normal address,
        // route, socket, marker, peer, deadline and cleanup checks unchanged.
        loopback_commands(check.script(ip, ip))
            .replace(
                &format!("nc -4 -n -l -s {ip} -p {} -w 8 -W 8 -q 205 3>&- 4<&- 2>/dev/null", check.port),
                &format!(
                    r#"d=$(mktemp -d)
    mkfifo "$d/ready"
    exec 5<>"$d/ready"
    rm "$d/ready"
    rmdir "$d"
    LC_ALL=C ncat -v -4 -n -l -i 8s {ip} {} 3>&- 4<&- 2>&5 5>&-"#,
                    check.port
                ),
            )
            .replace(
                "exec 1>&-",
                r#"exec 1>&-
    read -r -t 8 version <&5 || exit 1
    read -r -t 8 ready <&5 || exit 1
    case "$ready" in *"Listening on "*) ;; *) exit 1 ;; esac"#,
            )
    }

    #[cfg(target_os = "linux")]
    fn loopback_phone_listener(shell: &str) {
        let ip = Ipv4Addr::LOCALHOST;
        let check = Handshake::new().unwrap();
        let script = loopback_script(&check);
        let mut child =
            std::process::Command::new(shell).arg("-s").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        run_transfer(&mut child, &script, Listener::Phone(check), ip, ip).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "optional Linux shell integration with Bash and Ncat, loopback only"]
    fn loopback_phone_listener_shell() {
        loopback_phone_listener("bash");
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "optional Android-style shell integration with mksh and Ncat, loopback only"]
    fn loopback_phone_listener_mksh() {
        loopback_phone_listener("mksh");
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "optional Android-style shell integration with mksh and Ncat, loopback only"]
    fn control_disconnect_reaps_the_phone_listener() {
        let check = Handshake::new().unwrap();
        let script = loopback_script(&check);
        let mut child =
            std::process::Command::new("mksh").arg("-s").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap().take(512)).lines();
        input.write_all(script.as_bytes()).unwrap();
        assert_eq!(lines.next().unwrap().unwrap(), "started");
        input.write_all(b"check\n").unwrap();
        assert_eq!(lines.next().unwrap().unwrap(), "ready");
        drop(input);
        assert!(!child.wait().unwrap().success());
        // No timeout or retry. The shell's EXIT trap must have reaped its
        // own child before exit even though the PC never opened a connection.
        let _same_port = TcpListener::bind((Ipv4Addr::LOCALHOST, check.port)).unwrap();
    }
}
