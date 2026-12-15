# iDroid kernel function coverage

Run from the port worktree root to reproduce the report below.

```sh
set -eu
export LC_ALL=C
ref=$(git rev-parse --path-format=absolute --git-common-dir)/../out/ref/idroid
printf 'Snapshot %s, branch %s at %s, iDroid 2340844.\n\n' "$(date -I)" "$(git branch --show-current)" "$(git rev-parse --short HEAD)"
printf 'Counts measure same-module function names. A sole todo! or todo_port! placeholder is excluded. Static means an explicit static specifier.\n'
yes=0
total=0
for file in "$ref"/kernel/*.cpp; do
    base=$(basename "$file" .cpp)
    printf '\n## %s.cpp\n\n| C++ definition | Static | Rust fn | Status |\n| --- | --- | --- | --- |\n' "$base"
    rows=$(git -C "$ref" show "2340844:kernel/$base.cpp" | awk '
        FILENAME != "-" {
            line=$0; sub(/\/\/.*/, "", line)
            if (match(line, /^[ \t]*((pub(\([^)]*\))?|unsafe|async|const|extern "[^"]+") +)*fn +[[:alnum:]_]+/)) {
                name=substr(line,RSTART,RLENGTH); sub(/.*fn +/,"",name)
                body=substr(line,RLENGTH+1)
                while (body !~ /[{;]/ && getline line > 0) body=body " " line
                if (body !~ /[{]/) next
                sub(/^[^{]*[{]/,"",body)
                while (body !~ /}/ && getline line > 0) {sub(/\/\/.*/,"",line); body=body " " line}
                state[name]=(body ~ /^[ \t]*(todo|todo_port)![ \t]*\(.*\)[ \t]*;?[ \t]*}/ ? "todo!()" : "yes")
            }
            next
        }
        /^[[:alpha:]_\[]/ {
            sig=$0; sub(/\/\/.*/, "", sig)
            if (sig !~ /\(/ || sig ~ /^(static_assert|struct |class |using |typedef )/) next
            prefix=sig; sub(/\(.*/, "", prefix)
            if (prefix ~ /[=;]/ || !match(prefix,/[[:alpha:]_][[:alnum:]_:]*[ \t]*$/)) next
            cpp=substr(prefix,RSTART,RLENGTH); sub(/[ \t]+$/, "", cpp)
            if (cpp==prefix && cpp !~ /::/) next
            while (sig !~ /[;{]/ && getline line > 0) {sub(/\/\/.*/,"",line); sig=sig " " line}
            if (sig !~ /^[^;{]*[{]/) next
            name=cpp; sub(/.*::/,"",name)
            while (match(name,/[A-Z][A-Z][a-z]/)) name=substr(name,1,RSTART) "_" substr(name,RSTART+1)
            while (match(name,/[a-z0-9][A-Z]/)) name=substr(name,1,RSTART) "_" substr(name,RSTART+1)
            name=tolower(name)
            printf "| %c%s%c | %s | %c%s%c | %s |\n",96,cpp,96,(prefix ~ /(^| )static / ? "yes" : "no"),96,name,96,(name in state ? state[name] : "no")
        }' "runtime/ikernel/src/$base.rs" -)
    printf '%s\n' "$rows"
    set -- $(printf '%s\n' "$rows" | awk '/^[|]/{n++; if ($(NF-1)=="yes") p++} END{print p+0,n+0}')
    printf '\nported %s of %s\n' "$1" "$2"
    yes=$((yes + $1))
    total=$((total + $2))
done
printf '\nOverall ported %s of %s\n' "$yes" "$total"
```

Snapshot 2026-12-13, branch native-runtime/ikernel-rust at 1e259136, iDroid 2340844.

Counts measure same-module function names. A sole todo! or todo_port! placeholder is excluded. Static means an explicit static specifier.

## battery.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `watch_main` | no | `watch_main` | yes |
| `init` | no | `init` | yes |
| `wait_for_report` | no | `wait_for_report` | yes |
| `report` | no | `report` | yes |
| `current` | no | `current` | yes |
| `add_interest` | no | `add_interest` | yes |
| `before_fork` | no | `before_fork` | yes |
| `after_fork` | no | `after_fork` | yes |

ported 8 of 8

## bsd.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `gp` | no | `gp` | yes |
| `gstr` | no | `gstr` | yes |
| `host` | no | `host` | yes |
| `fd_guest_path` | no | `fd_guest_path` | yes |
| `disk_node` | no | `disk_node` | yes |
| `host_path_is_disk` | no | `host_path_is_disk` | yes |
| `fd_is_disk` | no | `fd_is_disk` | yes |
| `disk_stat` | no | `disk_stat` | yes |
| `at_path` | no | `at_path` | yes |
| `open_camera` | no | `open_camera` | yes |
| `open_haptic` | no | `open_haptic` | yes |
| `do_open` | no | `do_open` | yes |
| `do_stat` | no | `do_stat` | yes |
| `linux_prot` | no | `linux_prot` | yes |
| `do_mmap` | no | `do_mmap` | yes |
| `rlimit_resource` | no | `rlimit_resource` | yes |
| `fcntl_flags_from_linux` | no | `fcntl_flags_from_linux` | yes |
| `do_fcntl` | no | `do_fcntl` | yes |
| `baud_to_darwin` | no | `baud_to_darwin` | yes |
| `baud_to_linux` | no | `baud_to_linux` | yes |
| `termios_to_darwin` | no | `termios_to_darwin` | yes |
| `termios_to_linux` | no | `termios_to_linux` | yes |
| `do_ioctl_termios` | no | `do_ioctl_termios` | yes |
| `do_getdirentries64` | no | `do_getdirentries64` | yes |
| `ulock_shared` | no | `ulock_shared` | yes |
| `ulock_64` | no | `ulock_64` | yes |
| `ulock_result` | no | `ulock_result` | yes |
| `cv_useq` | no | `cv_useq` | yes |
| `psynch_cvwait` | no | `psynch_cvwait` | yes |
| `psynch_cvwake` | no | `psynch_cvwake` | yes |
| `psynch_cvsignal` | no | `psynch_cvsignal` | yes |
| `mutex_slot` | no | `mutex_slot` | yes |
| `rw_lower` | no | `rw_lower` | yes |
| `rw_higher` | no | `rw_higher` | yes |
| `rw_same` | no | `rw_same` | yes |
| `rw_diff` | no | `rw_diff` | yes |
| `rw_table_lock` | no | `rw_table_lock` | yes |
| `rw_table_unlock` | no | `rw_table_unlock` | yes |
| `rw_queue` | no | `rw_queue` | yes |
| `rw_enqueue` | no | `rw_enqueue` | yes |
| `rw_wake_first` | no | `rw_wake_first` | yes |
| `rw_count_to` | no | `rw_count_to` | yes |
| `rw_check_init` | no | `rw_check_init` | yes |
| `rw_grant` | no | `rw_grant` | yes |
| `psynch_rw_lock` | no | `psynch_rw_lock` | yes |
| `psynch_rw_unlock` | no | `psynch_rw_unlock` | yes |
| `reset_sync_after_fork` | no | `reset_sync_after_fork` | yes |
| `psynch_mutexwait` | no | `psynch_mutexwait` | yes |
| `psynch_mutexdrop` | no | `psynch_mutexdrop` | yes |
| `ulock_waiters_lock` | no | `ulock_waiters_lock` | yes |
| `ulock_waiters_unlock` | no | `ulock_waiters_unlock` | yes |
| `ulock_waiter_enter` | no | `ulock_waiter_enter` | yes |
| `ulock_waiter_leave` | no | `ulock_waiter_leave` | yes |
| `do_ulock_wait` | no | `do_ulock_wait` | yes |
| `do_ulock_wake` | no | `do_ulock_wake` | yes |
| `do_exit` | no | `do_exit` | yes |
| `eventlink_result` | no | `eventlink_result` | yes |
| `eventlink_wait_trap` | no | `eventlink_wait_trap` | yes |
| `bsd` | no | `bsd` | yes |

ported 59 of 59

## bsd_fd.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `getdirentries64` | no | `getdirentries64` | yes |

ported 1 of 1

## bsd_fs.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `gp` | no | `gp` | no |
| `gstr` | no | `gstr` | no |
| `host` | no | `host` | yes |
| `active_mounts` | no | `active_mounts` | yes |
| `mount_of` | no | `mount_of` | yes |
| `fill_statfs` | no | `fill_statfs` | yes |
| `fd_guest_path` | no | `fd_guest_path` | yes |
| `at_path` | no | `at_path` | yes |
| `at` | no | `at` | yes |
| `copy_in_path` | no | `copy_in_path` | yes |
| `cmn_size` | no | `cmn_size` | yes |
| `clone_tree` | no | `clone_tree` | yes |
| `vnode_type` | no | `vnode_type` | yes |
| `ino_key` | no | `ino_key` | yes |
| `record_inode_path` | no | `record_inode_path` | yes |
| `do_getattrlist` | no | `do_getattrlist` | yes |
| `xattr_name` | no | `xattr_name` | yes |
| `guest_may_write` | no | `guest_may_write` | yes |
| `do_setattrlist` | no | `do_setattrlist` | yes |
| `mount_point` | no | `mount_point` | yes |
| `lookup_inode_path` | no | `lookup_inode_path` | yes |
| `volume_dev` | no | `volume_dev` | yes |
| `volume_dev` | no | `volume_dev` | yes |
| `fs_call` | no | `fs_call` | yes |

ported 22 of 24

## bsd_if.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `gateway_to` | no | `gateway_to` | yes |
| `net_if_info` | no | `net_if_info` | yes |
| `read_blob` | no | `read_blob` | yes |
| `put_sin` | no | `put_sin` | yes |
| `net_rt_iflist` | no | `net_rt_iflist` | yes |
| `net_rt_dump` | no | `net_rt_dump` | yes |
| `net_if_mib` | no | `net_if_mib` | yes |
| `net_mib` | no | `net_mib` | yes |
| `net_route_write` | no | `net_route_write` | yes |
| `interface_list` | no | `interface_list` | yes |
| `connection_info` | no | `connection_info` | yes |
| `net_ioctl` | no | `net_ioctl` | yes |

ported 12 of 12

## bsd_lock.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `gp` | no | `gp` | yes |
| `do_fcntl_lock` | no | `do_fcntl_lock` | yes |

ported 2 of 2

## bsd_misc.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `gp` | no | `gp` | yes |
| `audit_table` | no | `audit_table` | yes |
| `audit_find_locked` | no | `audit_find_locked` | yes |
| `audit_alloc_locked` | no | `audit_alloc_locked` | yes |
| `audit_write_addr` | no | `audit_write_addr` | yes |
| `persona_fill` | no | `persona_fill` | yes |
| `personas` | no | `personas` | yes |
| `fileports` | no | `fileports` | yes |
| `fileport_makeport` | no | `fileport_makeport` | yes |
| `fileport_makefd` | no | `fileport_makefd` | yes |
| `persona_call` | no | `persona_call` | yes |
| `audit_auid_of` | no | `audit_auid_of` | yes |
| `misc_call` | no | `misc_call` | yes |

ported 13 of 13

## bsd_net.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `gp` | no | `gp` | yes |
| `host` | no | `host` | yes |
| `open_route_socket` | no | `open_route_socket` | yes |
| `set_inert_ctl` | no | `set_inert_ctl` | yes |
| `is_inert_ctl` | no | `is_inert_ctl` | yes |
| `local_dgram` | no | `local_dgram` | yes |
| `sent` | no | `sent` | yes |
| `fill_random` | no | `fill_random` | yes |
| `lo_name` | no | `lo_name` | yes |
| `lo_port` | no | `lo_port` | yes |
| `lo_bound_port` | no | `lo_bound_port` | yes |
| `inet_udp` | no | `inet_udp` | yes |
| `lo_stale` | no | `lo_stale` | yes |
| `lo_convert` | no | `lo_convert` | yes |
| `lo_route` | no | `lo_route` | yes |
| `lo_routed` | no | `lo_routed` | yes |
| `lo_sent` | no | `lo_sent` | yes |
| `lo_connected` | no | `lo_connected` | yes |
| `message_flags` | no | `message_flags` | yes |
| `darwin_cmsg_align` | no | `darwin_cmsg_align` | yes |
| `control_to_host` | no | `control_to_host` | no |
| `control_to_guest` | no | `control_to_guest` | yes |
| `socket_message` | no | `socket_message` | yes |
| `open_socket` | no | `open_socket` | yes |
| `loopback` | no | `loopback` | yes |
| `listen_socket` | no | `listen_socket` | yes |
| `accept_socket` | no | `accept_socket` | yes |
| `connect_socket` | no | `connect_socket` | yes |
| `socket_option` | no | `socket_option` | yes |
| `ipv4_route` | no | `ipv4_route` | no |
| `necp_action` | no | `necp_action` | yes |
| `resolve4_linux_dns` | no | `resolve4_linux_dns` | yes |
| `net_loopback` | no | `net_loopback` | yes |
| `net_route_fd` | no | `net_route_fd` | yes |
| `net_fd_closed` | no | `net_fd_closed` | yes |
| `net_lo_closing` | no | `net_lo_closing` | yes |
| `net_lo_reconnect` | no | `net_lo_reconnect` | yes |
| `net_lo_closed` | no | `net_lo_closed` | yes |
| `resolve4` | no | `resolve4` | yes |
| `net_call` | no | `net_call` | yes |

ported 38 of 40

## bsd_proc.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `exe_name` | no | `exe_name` | yes |
| `copy_out` | no | `copy_out` | yes |
| `proc_info_extended_id` | no | `proc_info_extended_id` | yes |
| `proc_info` | no | `proc_info` | yes |

ported 4 of 4

## bsd_sysctl.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `ncpu` | no | `ncpu` | yes |
| `memsize` | no | `memsize` | yes |
| `str` | no | `str` | yes |
| `i32` | no | `i32` | yes |
| `i64` | no | `i64` | yes |
| `by_name` | no | `by_name` | yes |
| `by_oid` | no | `by_oid` | yes |
| `read_value` | no | `read_value` | yes |
| `dyn_find` | no | `dyn_find` | yes |
| `dyn_read` | no | `dyn_read` | yes |
| `copy_in` | no | `copy_in` | yes |
| `copy_out` | no | `copy_out` | yes |
| `kern_proc_pid` | no | `kern_proc_pid` | yes |
| `sysctl` | no | `sysctl` | yes |
| `sysctlbyname` | no | `sysctlbyname` | yes |

ported 15 of 15

## codesign.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `be32` | no | `be32` | yes |
| `le32` | no | `le32` | yes |
| `sha256` | no | `sha256` | yes |
| `path_hash` | no | `path_hash` | yes |
| `load` | no | `load` | yes |
| `sig_of` | no | `sig_of` | yes |
| `copy_token` | no | `copy_token` | yes |
| `entitlement` | no | `entitlement` | yes |
| `csops` | no | `csops` | yes |

ported 9 of 9

## commpage.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `put` | no | `put` | yes |
| `cntfrq` | no | `cntfrq` | yes |
| `cntvct` | no | `cntvct` | yes |
| `capabilities` | no | `capabilities` | yes |
| `frequency` | no | `frequency` | yes |
| `absolute_time` | no | `absolute_time` | yes |
| `install` | no | `install` | yes |

ported 7 of 7

## darwin.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `err` | no | `err` | yes |
| `open_flags_to_linux` | no | `open_flags_to_linux` | yes |
| `dev_from_linux` | no | `dev_from_linux` | yes |
| `stat_from_linux` | no | `stat_from_linux` | yes |
| `set_guest_mode` | no | `set_guest_mode` | yes |
| `is_immutable_system_path` | no | `is_immutable_system_path` | yes |
| `set_guest_flags` | no | `set_guest_flags` | yes |
| `is_macos_sealed_guest_path` | no | `is_macos_sealed_guest_path` | yes |
| `is_macos_sealed_host_path` | no | `is_macos_sealed_host_path` | yes |
| `is_macos_sealed_fd` | no | `is_macos_sealed_fd` | yes |
| `get_guest_flags` | no | `get_guest_flags` | yes |
| `default_owner` | no | `default_owner` | yes |
| `set_owner` | no | `set_owner` | yes |
| `apply_guest_mode` | no | `apply_guest_mode` | yes |

ported 14 of 14

## gpu.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `give_back` | no | `give_back` | yes |
| `adopt` | no | `adopt` | yes |
| `dial` | no | `dial` | yes |
| `exchange` | no | `exchange` | yes |
| `take_connection` | no | `take_connection` | yes |
| `give_connection` | no | `give_connection` | yes |
| `end_client` | no | `end_client` | yes |
| `plain_call` | no | `plain_call` | yes |
| `tell_gone_ports` | no | `tell_gone_ports` | yes |
| `host_method` | no | `host_method` | yes |
| `use_record` | no | `use_record` | yes |
| `use_host` | no | `use_host` | yes |
| `present` | no | `present` | yes |
| `keep_from` | no | `keep_from` | yes |
| `kept_from` | no | `kept_from` | yes |
| `kept_from_here` | no | `kept_from_here` | yes |
| `open` | no | `open` | yes |
| `close` | no | `close` | yes |
| `reset` | no | `reset` | yes |
| `reset_after_fork` | no | `reset_after_fork` | yes |
| `method` | no | `method` | yes |
| `event_port_open` | no | `event_port_open` | yes |
| `event_method` | no | `event_method` | yes |
| `event_port_gone` | no | `event_port_gone` | yes |
| `display_call` | no | `display_call` | yes |
| `event_wait` | no | `event_wait` | yes |
| `event_signal` | no | `event_signal` | yes |
| `present_surface` | no | `present_surface` | yes |
| `any_call` | no | `any_call` | yes |
| `surface_ram` | no | `surface_ram` | yes |
| `surface_lock` | no | `surface_lock` | yes |
| `surface_gone` | no | `surface_gone` | yes |

ported 32 of 32

## hostlink.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `bool` | no | `bool` | no |
| `void` | no | `void` | no |
| `write_all` | no | `write_all` | yes |
| `read_all` | no | `read_all` | yes |
| `touch_main` | no | `touch_main` | yes |
| `now_ms` | no | `now_ms` | yes |
| `scan` | no | `scan` | yes |
| `serve_client` | no | `serve_client` | yes |
| `panel_bind_addr` | no | `panel_bind_addr` | yes |
| `listen_main` | no | `listen_main` | yes |
| `valid_battery_report` | no | `valid_battery_report` | yes |
| `battery_main` | no | `battery_main` | yes |
| `torch_cmd_watch` | no | `torch_cmd_watch` | yes |
| `torch_main` | no | `torch_main` | yes |
| `listen_unix` | no | `listen_unix` | yes |
| `audio_main` | no | `audio_main` | yes |
| `audio_open` | no | `audio_open` | yes |
| `volume_before_fork` | no | `volume_before_fork` | yes |
| `volume_after_fork` | no | `volume_after_fork` | yes |
| `volume_main` | no | `volume_main` | yes |
| `volume_open` | no | `volume_open` | yes |
| `start` | no | `start` | yes |
| `serve_battery` | no | `serve_battery` | yes |
| `battery_before_fork` | no | `battery_before_fork` | yes |
| `battery_after_fork` | no | `battery_after_fork` | yes |
| `serve_torch` | no | `serve_torch` | yes |
| `TorchSession::clear_owner_watch` | no | `clear_owner_watch` | yes |
| `TorchSession::sync_owner_watch` | no | `sync_owner_watch` | yes |
| `TorchSession::drop_client` | no | `drop_client` | yes |
| `TorchSession::send_desired` | no | `send_desired` | yes |
| `TorchSession::handle_poll` | no | `handle_poll` | yes |
| `TorchSession::shutdown` | no | `shutdown` | yes |
| `torch_before_fork` | no | `torch_before_fork` | yes |
| `torch_after_fork` | no | `torch_after_fork` | yes |
| `set_input_sink` | no | `set_input_sink` | yes |
| `power` | no | `power` | yes |
| `sensor_interval` | no | `sensor_interval` | yes |
| `set_scanout` | no | `set_scanout` | yes |
| `changed` | no | `changed` | yes |

ported 37 of 39

## identity.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `set` | no | `set` | yes |
| `apply` | no | `apply` | yes |
| `get` | no | `get` | yes |
| `display_scale` | no | `display_scale` | yes |
| `configure_display` | no | `configure_display` | yes |
| `phone` | no | `phone` | yes |
| `watch` | no | `watch` | yes |
| `mac` | no | `mac` | yes |
| `ios` | no | `ios` | yes |

ported 9 of 9

## iokit.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `init_panel_power` | no | `init_panel_power` | yes |
| `said_before` | no | `said_before` | yes |
| `equal` | no | `equal` | yes |
| `ser` | no | `ser` | yes |
| `serialize` | no | `serialize` | yes |
| `xml` | no | `xml` | yes |
| `add_node` | no | `add_node` | yes |
| `add_virtual_services` | no | `add_virtual_services` | yes |
| `add_network_stack` | no | `add_network_stack` | yes |
| `add_smc` | no | `add_smc` | yes |
| `add_haptics` | no | `add_haptics` | yes |
| `make_num` | no | `make_num` | yes |
| `set_prop` | no | `set_prop` | yes |
| `sync_display_timing` | no | `sync_display_timing` | yes |
| `size_disk` | no | `size_disk` | yes |
| `load` | no | `load` | yes |
| `battery_prop` | no | `battery_prop` | yes |
| `read_battery` | no | `read_battery` | yes |
| `node_properties` | no | `node_properties` | yes |
| `conforms` | no | `conforms` | yes |
| `plane_bit` | no | `plane_bit` | yes |
| `children_in` | no | `children_in` | yes |
| `name_matches` | no | `name_matches` | yes |
| `from_path` | no | `from_path` | yes |
| `path_of` | no | `path_of` | yes |
| `prop_match` | no | `prop_match` | yes |
| `matches` | no | `matches` | yes |
| `match_all` | no | `match_all` | yes |
| `release_fast_path` | no | `release_fast_path` | yes |
| `object_port` | no | `object_port` | yes |
| `iterator_port` | no | `iterator_port` | yes |
| `parse_matching` | no | `parse_matching` | yes |
| `describe` | no | `describe` | yes |
| `prop_bytes` | no | `prop_bytes` | yes |
| `ool_reply` | no | `ool_reply` | yes |
| `front_lock` | no | `front_lock` | yes |
| `front_unlock` | no | `front_unlock` | yes |
| `present` | no | `present` | yes |
| `frames_now_ns` | no | `frames_now_ns` | yes |
| `frames_now_ms` | no | `frames_now_ms` | yes |
| `frames_note` | no | `frames_note` | yes |
| `show_swaps` | no | `show_swaps` | yes |
| `swaps_blank` | no | `swaps_blank` | yes |
| `swap_event_name` | no | `swap_event_name` | yes |
| `swap_end` | no | `swap_end` | yes |
| `reset_after_fork` | no | `reset_after_fork` | yes |
| `hid_service` | no | `hid_service` | no |
| `hid_service_for` | no | `hid_service_for` | no |
| `now_ns` | no | `now_ns` | yes |
| `mach_time_of` | no | `mach_time_of` | yes |
| `touches_note` | no | `touches_note` | yes |
| `hid_enqueue` | no | `hid_enqueue` | yes |
| `touch_from_host` | no | `touch_from_host` | yes |
| `enqueue_key` | no | `enqueue_key` | yes |
| `wheel_from_host` | no | `wheel_from_host` | yes |
| `motion_from_host` | no | `motion_from_host` | yes |
| `orientation_from_host` | no | `orientation_from_host` | yes |
| `device_motion_from_host` | no | `device_motion_from_host` | yes |
| `motion_sensor_of` | no | `motion_sensor_of` | no |
| `hid_node_of` | no | `hid_node_of` | yes |
| `motion_sensor_of` | no | `motion_sensor_of` | no |
| `motion_properties` | no | `motion_properties` | yes |
| `pointer_from_host` | no | `pointer_from_host` | yes |
| `input_from_host` | no | `input_from_host` | yes |
| `submit_button` | no | `submit_button` | yes |
| `deliver_buttons` | no | `deliver_buttons` | yes |
| `button_method` | no | `button_method` | yes |
| `accepting` | no | `accepting` | yes |
| `num_of` | no | `num_of` | yes |
| `surface_props` | no | `surface_props` | yes |
| `init_input` | no | `init_input` | yes |
| `disk_node` | no | `disk_node` | yes |
| `user_client_trap` | no | `user_client_trap` | yes |
| `serve` | no | `serve` | yes |
| `init` | no | `init` | yes |

ported 71 of 75

## iosurface.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `file_of` | no | `file_of` | yes |
| `find` | no | `find` | yes |
| `ram_room` | no | `ram_room` | no |
| `local` | no | `local` | yes |
| `align` | no | `align` | yes |
| `layout_rows` | no | `layout_rows` | yes |
| `layout` | no | `layout` | yes |
| `attach` | no | `attach` | yes |
| `detach` | no | `detach` | yes |
| `drop_global` | no | `drop_global` | yes |
| `reply` | no | `reply` | yes |
| `word` | no | `word` | yes |
| `lookup` | no | `lookup` | yes |
| `port_gone` | no | `port_gone` | yes |
| `init` | no | `init` | yes |
| `reset` | no | `reset` | yes |
| `reset_after_fork` | no | `reset_after_fork` | yes |
| `create_failed` | no | `create_failed` | yes |
| `method` | no | `method` | yes |
| `trap` | no | `trap` | yes |
| `hold` | no | `hold` | yes |
| `unhold` | no | `unhold` | yes |
| `pages_for_gpu` | no | `pages_for_gpu` | yes |
| `cpu_reads` | no | `cpu_reads` | yes |

ported 23 of 24

## ipc.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `names` | no | `names` | yes |
| `rev` | no | `rev` | yes |
| `note_rev_task` | no | `note_rev_task` | yes |
| `remove_rev_task` | no | `remove_rev_task` | yes |
| `set_rev` | no | `set_rev` | yes |
| `clear_rev` | no | `clear_rev` | yes |
| `name_of` | no | `name_of` | yes |
| `index_of` | no | `index_of` | yes |
| `entry_in` | no | `entry_in` | yes |
| `entry` | no | `entry` | yes |
| `free_port` | no | `free_port` | yes |
| `alloc_port` | no | `alloc_port` | yes |
| `port_key` | no | `port_key` | yes |
| `port_for_key` | no | `port_for_key` | yes |
| `alloc_name_in` | no | `alloc_name_in` | yes |
| `owner_link` | no | `owner_link` | yes |
| `owner_unlink` | no | `owner_unlink` | yes |
| `alloc_name` | no | `alloc_name` | yes |
| `port_alive` | no | `port_alive` | yes |
| `make_notify_ref` | no | `make_notify_ref` | yes |
| `notify_alive` | no | `notify_alive` | yes |
| `so_dn_add` | no | `so_dn_add` | yes |
| `so_dn_remove` | no | `so_dn_remove` | yes |
| `detach_dn_notify` | no | `detach_dn_notify` | yes |
| `free_name_in` | no | `free_name_in` | yes |
| `free_name` | no | `free_name` | yes |
| `post_hook` | no | `post_hook` | yes |
| `wake` | no | `wake` | yes |
| `list_add` | no | `list_add` | yes |
| `list_remove` | no | `list_remove` | yes |
| `list_free` | no | `list_free` | yes |
| `in_set` | no | `in_set` | yes |
| `leave_sets` | no | `leave_sets` | yes |
| `destroy_set` | no | `destroy_set` | yes |
| `notify` | no | `notify` | yes |
| `drop_io_callbacks` | no | `drop_io_callbacks` | yes |
| `handle_object` | no | `handle_object` | yes |
| `eventlink_peer` | no | `eventlink_peer` | yes |
| `eventlink_end` | no | `eventlink_end` | yes |
| `drop_send` | no | `drop_send` | yes |
| `notify_send_once` | no | `notify_send_once` | yes |
| `release_right` | no | `release_right` | yes |
| `destroy_msg` | no | `destroy_msg` | yes |
| `enqueue` | no | `enqueue` | yes |
| `kill_port` | no | `kill_port` | yes |
| `insert_in` | no | `insert_in` | yes |
| `insert` | no | `insert` | yes |
| `insert_notify_prev` | no | `insert_notify_prev` | yes |
| `result_type` | no | `result_type` | yes |
| `copyin` | no | `copyin` | yes |
| `trailer_size` | no | `trailer_size` | yes |
| `desc_size` | no | `desc_size` | yes |
| `msg_size` | no | `msg_size` | yes |
| `copyin_msg` | no | `copyin_msg` | yes |
| `free_msg_storage` | no | `free_msg_storage` | yes |
| `activate_io_interest` | no | `activate_io_interest` | yes |
| `prepare_copyout_msg` | no | `prepare_copyout_msg` | yes |
| `finish_copyout_msg` | no | `finish_copyout_msg` | yes |
| `ready_port` | no | `ready_port` | yes |
| `receive` | no | `receive` | yes |
| `futex_private_wait` | no | `futex_private_wait` | yes |
| `futex_private_wake` | no | `futex_private_wake` | yes |
| `timer_look` | no | `timer_look` | yes |
| `timer_main` | no | `timer_main` | yes |
| `kick_timer` | no | `kick_timer` | yes |
| `watch_main` | no | `watch_main` | yes |
| `start_watch` | no | `start_watch` | yes |
| `new_task` | no | `new_task` | yes |
| `init` | no | `init` | yes |
| `current_task` | no | `current_task` | yes |
| `task_create_for_spawn` | no | `task_create_for_spawn` | yes |
| `become_task` | no | `become_task` | yes |
| `task_destroy` | no | `task_destroy` | yes |
| `pid_of_task` | no | `pid_of_task` | yes |
| `task_port_name` | no | `task_port_name` | yes |
| `special_port_get` | no | `special_port_get` | yes |
| `special_port_set` | no | `special_port_set` | yes |
| `host_special_get` | no | `host_special_get` | yes |
| `host_special_set` | no | `host_special_set` | yes |
| `registered_get` | no | `registered_get` | yes |
| `registered_set` | no | `registered_set` | yes |
| `kobject_port` | no | `kobject_port` | yes |
| `kobject_destroy` | no | `kobject_destroy` | yes |
| `kobject_of` | no | `kobject_of` | yes |
| `semaphore_create` | no | `semaphore_create` | yes |
| `semaphore_port` | yes | `semaphore_port` | yes |
| `not_a_semaphore` | yes | `not_a_semaphore` | yes |
| `semaphore_destroy` | no | `semaphore_destroy` | yes |
| `semaphore_signal` | no | `semaphore_signal` | yes |
| `semaphore_wait` | no | `semaphore_wait` | yes |
| `eventlink_create` | no | `eventlink_create` | yes |
| `eventlink_port` | yes | `eventlink_port` | yes |
| `eventlink_destroy` | no | `eventlink_destroy` | yes |
| `eventlink_associate` | no | `eventlink_associate` | yes |
| `eventlink_wait` | no | `eventlink_wait` | yes |
| `eventlink_signal` | no | `eventlink_signal` | yes |
| `port_allocate` | no | `port_allocate` | yes |
| `port_construct` | no | `port_construct` | yes |
| `port_destruct` | no | `port_destruct` | yes |
| `fixed_kobj` | no | `fixed_kobj` | yes |
| `port_deallocate` | no | `port_deallocate` | yes |
| `port_get_refs` | no | `port_get_refs` | yes |
| `port_mod_refs` | no | `port_mod_refs` | yes |
| `port_insert_right` | no | `port_insert_right` | yes |
| `port_insert_member` | no | `port_insert_member` | yes |
| `port_extract_member` | no | `port_extract_member` | yes |
| `port_move_member` | no | `port_move_member` | yes |
| `port_type` | no | `port_type` | yes |
| `port_request_notification` | no | `port_request_notification` | yes |
| `port_get_attributes` | no | `port_get_attributes` | yes |
| `port_set_attributes` | no | `port_set_attributes` | yes |
| `port_get_context` | no | `port_get_context` | yes |
| `port_set_context` | no | `port_set_context` | yes |
| `port_is_receive` | no | `port_is_receive` | yes |
| `io_interest_create` | no | `io_interest_create` | yes |
| `io_interest_cancel` | no | `io_interest_cancel` | yes |
| `io_interest_notify` | no | `io_interest_notify` | yes |
| `kernel_send` | no | `kernel_send` | yes |
| `mach_msg` | no | `mach_msg` | yes |
| `peek` | no | `peek` | yes |
| `receive_into` | no | `receive_into` | yes |
| `set_ready_hook` | no | `set_ready_hook` | yes |
| `clear_ready_hook` | no | `clear_ready_hook` | yes |
| `mk_timer_create` | no | `mk_timer_create` | yes |
| `mk_timer_destroy` | no | `mk_timer_destroy` | yes |
| `mk_timer_arm` | no | `mk_timer_arm` | yes |
| `mk_timer_cancel` | no | `mk_timer_cancel` | yes |

ported 127 of 127

## isa_compat.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `fp_context` | no | `fp_context` | yes |
| `jscvt` | no | `jscvt` | yes |
| `generic_code` | no | `generic_code` | yes |
| `address_pac` | no | `address_pac` | yes |
| `ldapr` | no | `ldapr` | yes |
| `init` | no | `init` | yes |
| `host_counter` | yes | `host_counter` | yes |
| `host_frequency` | yes | `host_frequency` | yes |
| `emulate` | no | `emulate` | yes |

ported 9 of 9

## kevent.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `is_manager` | no | `is_manager` | yes |
| `queue_wake` | no | `queue_wake` | yes |
| `temp_unlock` | no | `temp_unlock` | yes |
| `wl_slot_hash` | no | `wl_slot_hash` | yes |
| `wl_hash_rebuild` | no | `wl_hash_rebuild` | yes |
| `wl_hash_find` | no | `wl_hash_find` | yes |
| `wl_hash_insert` | no | `wl_hash_insert` | yes |
| `ns_to_abs` | no | `ns_to_abs` | yes |
| `activate` | no | `activate` | yes |
| `signal_kq` | no | `signal_kq` | yes |
| `port_ready` | no | `port_ready` | yes |
| `set_sock_connecting` | no | `set_sock_connecting` | yes |
| `is_sock_connecting` | no | `is_sock_connecting` | yes |
| `epoll_events` | no | `epoll_events` | yes |
| `update_epoll` | no | `update_epoll` | yes |
| `epoll_main` | no | `epoll_main` | yes |
| `free_knote` | no | `free_knote` | yes |
| `attach_knote` | no | `attach_knote` | yes |
| `detach_knote` | no | `detach_knote` | yes |
| `wl_lock_owner` | no | `wl_lock_owner` | yes |
| `wl_watchdog` | no | `wl_watchdog` | yes |
| `timer_main` | no | `timer_main` | yes |
| `proc_check` | no | `proc_check` | yes |
| `proc_main` | no | `proc_main` | yes |
| `start_threads` | no | `start_threads` | yes |
| `kick_timers` | no | `kick_timers` | yes |
| `epoll_arm` | no | `epoll_arm` | yes |
| `timer_set` | no | `timer_set` | yes |
| `find` | no | `find` | yes |
| `drop` | no | `drop` | yes |
| `record` | no | `record` | yes |
| `apply` | no | `apply` | yes |
| `wl_stale` | no | `wl_stale` | yes |
| `produce` | no | `produce` | yes |
| `collect` | no | `collect` | yes |
| `kq_from_fd` | no | `kq_from_fd` | yes |
| `workq_kq` | no | `workq_kq` | yes |
| `load` | no | `load` | yes |
| `stride` | no | `stride` | yes |
| `store` | no | `store` | yes |
| `reclaim_workloops` | no | `reclaim_workloops` | yes |
| `find_workloop` | no | `find_workloop` | yes |
| `apply_workloop` | no | `apply_workloop` | yes |
| `workloop_collect` | no | `workloop_collect` | yes |
| `socket_connecting` | no | `socket_connecting` | yes |
| `fd_replaced` | no | `fd_replaced` | yes |
| `fd_closed` | no | `fd_closed` | yes |
| `reset_after_fork` | no | `reset_after_fork` | yes |
| `kqueue_create` | no | `kqueue_create` | yes |
| `workloop_ctl` | no | `workloop_ctl` | yes |
| `kevent` | no | `kevent` | yes |
| `workq_collect` | no | `workq_collect` | yes |
| `workq_apply` | no | `workq_apply` | yes |
| `workq_pending` | no | `workq_pending` | yes |
| `dump_state` | yes | `dump_state` | yes |
| `dump_recent` | no | `dump_recent` | yes |

ported 56 of 56

## loader.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `cache_guest_path` | no | `cache_guest_path` | yes |
| `rd` | no | `rd` | no |
| `be32` | no | `be32` | yes |
| `be64` | no | `be64` | yes |
| `is_cache_file` | no | `is_cache_file` | yes |
| `to_host_prot` | no | `to_host_prot` | yes |
| `map_cache_file` | no | `map_cache_file` | yes |
| `make_dynamic_region` | no | `make_dynamic_region` | yes |
| `restore_metal_compositor` | no | `restore_metal_compositor` | yes |
| `restore_replaced_words` | no | `restore_replaced_words` | yes |
| `set_counter_rate` | no | `set_counter_rate` | yes |
| `encode_b` | no | `encode_b` | yes |
| `is_safe_svc_next` | no | `is_safe_svc_next` | yes |
| `alloc_trampoline_near` | no | `alloc_trampoline_near` | yes |
| `emit_svc_trampoline` | no | `emit_svc_trampoline` | yes |
| `patch_pages_words` | no | `patch_pages_words` | yes |
| `patch_shared_cache_fast_svc` | no | `patch_shared_cache_fast_svc` | yes |
| `register_file` | no | `register_file` | yes |
| `known_path` | no | `known_path` | yes |
| `shared_cache_dir` | no | `shared_cache_dir` | yes |
| `map_shared_cache` | no | `map_shared_cache` | yes |
| `reset_and_map_shared_cache` | no | `reset_and_map_shared_cache` | yes |
| `rewrite_tpidrro` | no | `rewrite_tpidrro` | yes |
| `map_macho` | yes | `map_macho` | yes |
| `map_executable` | no | `map_executable` | yes |
| `map_dylinker` | no | `map_dylinker` | yes |
| `build_stack` | no | `build_stack` | yes |

ported 26 of 27

## log.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `g_log_full_mask` | no | `g_log_full_mask` | yes |
| `log_program` | no | `log_program` | yes |
| `log_init` | no | `log_init` | yes |
| `is_log_file` | no | `is_log_file` | yes |
| `vlogf` | no | `vlogf` | yes |
| `logf` | no | `logf` | no |
| `fatal` | no | `fatal` | no |

ported 5 of 7

## mach.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `new_port_name` | no | `new_port_name` | yes |
| `put` | no | `put` | yes |
| `get` | no | `get` | yes |
| `host_prot` | no | `host_prot` | yes |
| `vm_allocate` | no | `vm_allocate` | yes |
| `mach_msg2` | no | `mach_msg2` | yes |
| `mach` | no | `mach` | yes |

ported 7 of 7

## main.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `usage` | no | `usage` | yes |
| `parse_log` | no | `parse_log` | yes |
| `host_rejects_syscall` | no | `host_rejects_syscall` | yes |
| `main` | no | `main` | yes |

ported 4 of 4

## memobj.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `record_completed_remote` | no | `record_completed_remote` | yes |
| `invalidate_completed_remote` | no | `invalidate_completed_remote` | yes |
| `retry_completed_remote` | no | `retry_completed_remote` | yes |
| `wait_remote_slot` | no | `wait_remote_slot` | yes |
| `erase_slot_locked` | no | `erase_slot_locked` | yes |
| `insert_slot_locked` | no | `insert_slot_locked` | yes |
| `remove_overlap_locked` | no | `remove_overlap_locked` | yes |
| `ensure_table` | no | `ensure_table` | yes |
| `file_of` | no | `file_of` | yes |
| `fd_for` | no | `fd_for` | yes |
| `free_entry` | no | `free_entry` | yes |
| `collect` | no | `collect` | yes |
| `retain` | no | `retain` | yes |
| `port_for` | no | `port_for` | yes |
| `reclaim_dead_remote` | no | `reclaim_dead_remote` | yes |
| `realize_remote_map` | no | `realize_remote_map` | yes |
| `publish_split_remote` | no | `publish_split_remote` | yes |
| `new_backing` | no | `new_backing` | yes |
| `read_guest_bytes` | no | `read_guest_bytes` | yes |
| `safe_copy_from_guest` | no | `safe_copy_from_guest` | yes |
| `visit_maps` | no | `visit_maps` | yes |
| `map_info` | no | `map_info` | yes |
| `find_local_covering` | no | `find_local_covering` | yes |
| `writable_cow_range` | no | `writable_cow_range` | yes |
| `mapping_access_failure` | no | `mapping_access_failure` | yes |
| `snapshot_prot` | no | `snapshot_prot` | yes |
| `classify_copy_target` | no | `classify_copy_target` | yes |
| `stage_source` | no | `stage_source` | yes |
| `write_fault_reason` | no | `write_fault_reason` | yes |
| `write_guest_bytes` | no | `write_guest_bytes` | yes |
| `writable_now` | no | `writable_now` | yes |
| `can_store` | no | `can_store` | yes |
| `unwritten_copy` | no | `unwritten_copy` | yes |
| `zero_refusal` | no | `zero_refusal` | yes |
| `zero_refused_at` | no | `zero_refused_at` | yes |
| `zero_mappings` | no | `zero_mappings` | yes |
| `copy_bytes` | no | `copy_bytes` | yes |
| `begin_cow_guard` | no | `begin_cow_guard` | yes |
| `commit_cow_guard` | no | `commit_cow_guard` | yes |
| `abort_cow_guard` | no | `abort_cow_guard` | yes |
| `entry_backing_maps` | no | `entry_backing_maps` | yes |
| `init` | no | `init` | yes |
| `port_gone` | no | `port_gone` | yes |
| `on_write_fault` | no | `on_write_fault` | yes |
| `prepare_write` | no | `prepare_write` | yes |
| `on_unmap` | no | `on_unmap` | yes |
| `on_protect` | no | `on_protect` | yes |
| `reset_local` | no | `reset_local` | yes |
| `reset_lock_after_fork` | no | `reset_lock_after_fork` | yes |
| `logical_prot` | no | `logical_prot` | yes |
| `zero` | no | `zero` | yes |
| `vm_copy` | no | `vm_copy` | yes |
| `make_entry` | no | `make_entry` | yes |
| `map_entry` | no | `map_entry` | yes |
| `share_range` | no | `share_range` | yes |
| `remap` | no | `remap` | yes |
| `task_gone` | no | `task_gone` | yes |
| `map_entry_remote` | no | `map_entry_remote` | yes |
| `remap_remote` | no | `remap_remote` | yes |
| `on_remote_fault` | no | `on_remote_fault` | yes |

ported 60 of 60

## mig.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `routine_name` | no | `routine_name` | yes |
| `arg` | no | `arg` | yes |
| `ncpu` | no | `ncpu` | yes |
| `memsize` | no | `memsize` | yes |
| `host_info` | no | `host_info` | yes |
| `task_info` | no | `task_info` | yes |
| `parse` | no | `parse` | yes |
| `kobject` | no | `kobject` | yes |
| `serve` | no | `serve` | yes |

ported 9 of 9

## path.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `append` | no | `append` | yes |
| `pop` | no | `pop` | yes |
| `to_host` | no | `to_host` | yes |
| `set_root` | no | `set_root` | yes |
| `root` | no | `root` | yes |
| `root_len` | no | `root_len` | yes |
| `set_shm_parent` | no | `set_shm_parent` | yes |
| `shm_dir` | no | `shm_dir` | yes |
| `cwd` | no | `cwd` | yes |
| `chdir` | no | `chdir` | yes |
| `resolve` | no | `resolve` | no |
| `network_cache_link` | no | `network_cache_link` | yes |
| `publish_blob` | no | `publish_blob` | yes |
| `link_fallback` | no | `link_fallback` | yes |
| `unlink_file` | no | `unlink_file` | yes |

ported 14 of 15

## proc.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `fork_guest` | no | `fork_guest` | yes |
| `self` | no | `self` | no |
| `take_task` | no | `take_task` | yes |
| `discard_child` | no | `discard_child` | yes |
| `set_comm` | no | `set_comm` | yes |
| `note_exec` | no | `note_exec` | yes |
| `by_pid` | no | `by_pid` | yes |
| `adopt_persona` | no | `adopt_persona` | yes |
| `by_host_pid` | no | `by_host_pid` | yes |
| `only_matches` | no | `only_matches` | yes |
| `guest_env` | no | `guest_env` | yes |
| `copy_strings` | no | `copy_strings` | yes |
| `wait_status_to_darwin` | no | `wait_status_to_darwin` | yes |
| `darwin_signal_to_linux` | no | `darwin_signal_to_linux` | yes |
| `linux_signal_to_darwin` | no | `linux_signal_to_darwin` | yes |
| `shared_slot` | no | `shared_slot` | yes |
| `init_first` | no | `init_first` | yes |
| `self_pid` | no | `self_pid` | yes |
| `events_word` | no | `events_word` | yes |
| `event_state` | no | `event_state` | yes |
| `task_of_pid` | no | `task_of_pid` | yes |
| `exec_image` | no | `exec_image` | yes |
| `on_exit` | no | `on_exit` | yes |
| `memorystatus_level` | no | `memorystatus_level` | yes |
| `protected_daemon` | no | `protected_daemon` | yes |
| `shed_under_pressure` | no | `shed_under_pressure` | yes |
| `poll_children` | no | `poll_children` | yes |
| `posix_spawn` | no | `posix_spawn` | yes |
| `fork` | no | `fork` | yes |
| `execve` | no | `execve` | yes |
| `assumed` | yes | `assumed` | yes |
| `cred` | no | `cred` | yes |
| `assumed_identity` | no | `assumed_identity` | yes |
| `assume_identity` | no | `assume_identity` | yes |
| `set_sandboxed` | no | `set_sandboxed` | yes |
| `sandboxed` | no | `sandboxed` | yes |
| `set_container` | no | `set_container` | yes |
| `container_of_pid` | no | `container_of_pid` | yes |
| `persona_of_pid` | no | `persona_of_pid` | yes |
| `asid` | no | `asid` | yes |
| `set_asid` | no | `set_asid` | yes |
| `asid_of_pid` | no | `asid_of_pid` | yes |
| `cred_of_pid` | no | `cred_of_pid` | yes |
| `host_pids` | no | `host_pids` | yes |
| `host_pid_of` | no | `host_pid_of` | yes |
| `setsid` | no | `setsid` | yes |
| `getsid` | no | `getsid` | yes |
| `setpgid` | no | `setpgid` | yes |
| `getpgid` | no | `getpgid` | yes |
| `pgid_of` | no | `pgid_of` | yes |
| `host_pgid_of_guest` | no | `host_pgid_of_guest` | yes |
| `guest_pgid_of_host` | no | `guest_pgid_of_host` | yes |
| `guest_pid_of` | no | `guest_pid_of` | yes |
| `wait4` | no | `wait4` | yes |
| `kill` | no | `kill` | yes |
| `path_of` | no | `path_of` | yes |
| `ppid_of` | no | `ppid_of` | yes |
| `info_of_pid` | no | `info_of_pid` | yes |
| `getppid` | no | `getppid` | yes |
| `suspend_resume` | no | `suspend_resume` | yes |
| `task_suspend_resume` | no | `task_suspend_resume` | yes |

ported 60 of 61

## shm.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `class_of` | no | `class_of` | yes |
| `ticks` | no | `ticks` | yes |
| `tick_rate` | no | `tick_rate` | yes |
| `thread_alive` | no | `thread_alive` | yes |
| `Lock::lock` | no | `lock` | yes |
| `Lock::unlock` | no | `unlock` | yes |
| `futex_wake_one` | no | `futex_wake_one` | yes |
| `futex_wake_all` | no | `futex_wake_all` | yes |
| `wake_all` | no | `wake_all` | yes |
| `wait` | no | `wait` | yes |
| `init` | no | `init` | yes |
| `alloc` | no | `alloc` | yes |
| `zero` | no | `zero` | yes |
| `free` | no | `free` | yes |

ported 14 of 14

## signals.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `create_host_thread` | no | `create_host_thread` | yes |
| `dump_signal_mask` | yes | `dump_signal_mask` | yes |
| `thread_gone` | no | `thread_gone` | yes |
| `take_retired` | no | `take_retired` | yes |
| `live_add` | no | `live_add` | yes |
| `live_remove` | no | `live_remove` | yes |
| `live_find` | no | `live_find` | yes |
| `futex` | no | `futex` | yes |
| `load` | no | `load` | no |
| `park` | no | `park` | yes |
| `call_enter` | no | `call_enter` | yes |
| `call_leave` | no | `call_leave` | yes |
| `stop_if_suspended` | no | `stop_if_suspended` | yes |
| `thread_suspend_port` | no | `thread_suspend_port` | yes |
| `thread_resume_port` | no | `thread_resume_port` | yes |
| `thread_get_state_port` | no | `thread_get_state_port` | yes |
| `thread_retire` | no | `thread_retire` | yes |
| `threads_retired_reset` | no | `threads_retired_reset` | yes |
| `thread_prepare` | no | `thread_prepare` | yes |
| `current_thread` | no | `current_thread` | yes |
| `log_guest_frames` | no | `log_guest_frames` | yes |
| `read_guest` | no | `read_guest` | yes |
| `read_guest_string` | no | `read_guest_string` | yes |
| `log_crash_messages` | no | `log_crash_messages` | yes |
| `poke` | no | `poke` | yes |
| `is_branch` | no | `is_branch` | yes |
| `probe_hit` | no | `probe_hit` | yes |
| `crash_report` | no | `crash_report` | yes |
| `emulate_sysreg` | no | `emulate_sysreg` | yes |
| `dump_guest_threads` | no | `dump_guest_threads` | yes |
| `idroid_thread_host_for_enter` | no | `idroid_thread_host_for_enter` | yes |
| `idroid_fast_svc_dispatch` | no | `idroid_fast_svc_dispatch` | yes |
| `idroid_signal_dispatch` | no | `idroid_signal_dispatch` | yes |
| `probe_add` | no | `probe_add` | yes |
| `probes_enable` | no | `probes_enable` | yes |
| `probe_tick` | no | `probe_tick` | yes |
| `poke_add` | no | `poke_add` | yes |
| `probes_arm` | no | `probes_arm` | yes |
| `install_signal_handlers` | no | `install_signal_handlers` | yes |
| `install_seccomp` | no | `install_seccomp` | yes |

ported 39 of 40

## threads.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `futex` | no | `futex` | yes |
| `host_thread_main` | no | `host_thread_main` | yes |
| `is_constrained` | no | `is_constrained` | yes |
| `upcall_from_priority` | no | `upcall_from_priority` | yes |
| `wq_regs` | no | `wq_regs` | yes |
| `new_worker` | no | `new_worker` | no |
| `start_worker` | no | `start_worker` | no |
| `worker_of` | no | `worker_of` | yes |
| `park_until_request` | no | `park_until_request` | yes |
| `wq_start_regs` | no | `wq_start_regs` | yes |
| `restart` | no | `restart` | yes |
| `park_worker` | no | `park_worker` | yes |
| `workloop_request` | no | `workloop_request` | yes |
| `reset_after_fork` | no | `reset_after_fork` | yes |
| `kill_others` | no | `kill_others` | yes |
| `kevent_request` | no | `kevent_request` | yes |
| `spawn` | no | `spawn` | yes |
| `bsdthread_create` | no | `bsdthread_create` | yes |
| `bsdthread_terminate` | no | `bsdthread_terminate` | yes |
| `workq_kernreturn` | no | `workq_kernreturn` | yes |

ported 18 of 20

## torch.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `refresh_has_writable_dev_locked` | no | `refresh_has_writable_dev_locked` | yes |
| `request_from` | no | `request_from` | yes |
| `release_owner` | no | `release_owner` | yes |
| `status_watch_main` | no | `status_watch_main` | yes |
| `send_status_if_newer` | no | `send_status_if_newer` | yes |
| `device_main` | no | `device_main` | yes |
| `init` | no | `init` | yes |
| `valid_status` | no | `valid_status` | yes |
| `valid_request` | no | `valid_request` | yes |
| `set_bridge_enabled` | no | `set_bridge_enabled` | yes |
| `report_status` | no | `report_status` | yes |
| `report_disconnect` | no | `report_disconnect` | yes |
| `current_status` | no | `current_status` | yes |
| `request` | no | `request` | yes |
| `on_process_exit` | no | `on_process_exit` | yes |
| `release_process` | no | `release_process` | yes |
| `desired` | no | `desired` | yes |
| `cmd_generation` | no | `cmd_generation` | yes |
| `wake_cmd_watchers` | no | `wake_cmd_watchers` | yes |
| `open_device` | no | `open_device` | yes |
| `is_inherited_writable` | no | `is_inherited_writable` | yes |
| `is_writable_fd` | no | `is_writable_fd` | yes |
| `before_fork` | no | `before_fork` | yes |
| `after_fork` | no | `after_fork` | yes |

ported 24 of 24

## trap.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `log_frames` | no | `log_frames` | yes |
| `bsd_name` | no | `bsd_name` | yes |
| `mach_name` | no | `mach_name` | yes |
| `dispatch` | no | `dispatch` | yes |
| `guest_crashed` | no | `guest_crashed` | yes |

ported 5 of 5

## vm.cpp

| C++ definition | Static | Rust fn | Status |
| --- | --- | --- | --- |
| `overlaps_ro_cache` | no | `overlaps_ro_cache` | yes |
| `any_used` | no | `any_used` | yes |
| `first_used_in_range` | no | `first_used_in_range` | yes |
| `set_range_bits` | no | `set_range_bits` | yes |
| `set_range` | no | `set_range` | yes |
| `clear_outside_nesting` | no | `clear_outside_nesting` | yes |
| `reserve_all` | no | `reserve_all` | yes |
| `reset` | no | `reset` | yes |
| `reset_keeping` | no | `reset_keeping` | yes |
| `set_ro_cache_ranges` | no | `set_ro_cache_ranges` | yes |
| `note_ro_cache_write` | no | `note_ro_cache_write` | yes |
| `ro_cache_dirty` | no | `ro_cache_dirty` | yes |
| `clear_ro_cache_dirty` | no | `clear_ro_cache_dirty` | yes |
| `mark` | no | `mark` | yes |
| `is_free` | no | `is_free` | yes |
| `allocate` | no | `allocate` | yes |
| `release` | no | `release` | yes |
| `is_heap_tag` | no | `is_heap_tag` | yes |
| `map_anon` | no | `map_anon` | yes |
| `protect` | no | `protect` | yes |
| `deallocate` | no | `deallocate` | yes |
| `write_code` | no | `write_code` | yes |
| `monotonic_ns` | no | `monotonic_ns` | yes |
| `make_shareable` | no | `make_shareable` | yes |
| `share_at` | no | `share_at` | yes |
| `write_held` | no | `write_held` | yes |

ported 26 of 26

Overall ported 879 of 898

## Rust functions with placeholder-only bodies

None. `rg -n '\b(todo|unimplemented)\s*!' runtime/ikernel/src` found no invocations. The coverage tables also check the project-specific `todo_port!` macro.
