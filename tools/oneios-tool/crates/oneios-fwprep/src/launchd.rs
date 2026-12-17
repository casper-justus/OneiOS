// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use plist::{Dictionary, Value};

use crate::flags::FlagSet;
use crate::plistx::{b, dict, marshal_binary, marshal_xml_indent, s, str_field, strs, unmarshal};
use crate::util::{errorf, path_err, read_file, remove, rename, write_file, write_file_atomic, Error, Result};

const LAUNCHD_PRUNE_VERSION: &[u8] = b"p1-2-v19\n";
const LAUNCHD_PREVIOUS_VERSION: &[u8] = b"p1-2-v18\n";
const DUETEXPERTD: &str = "com.apple.duetexpertd";
const MOBILEASSETD: &str = "com.apple.mobileassetd";
const WIFIP2PD: &str = "com.apple.wifip2pd";
// AirPlaySender's CoreUtils pairing client uses com.apple.PairingManager.
const RAPPORTD: &str = "com.apple.rapportd";
// 24B156 clients retry these missing Mach lookups continuously. Keep just
// the stock listeners, never their notification and activity triggers.
const DEVICEACCESSD: &str = "com.apple.deviceaccessd";
const COREDUETD: &str = "com.apple.coreduetd";
const BIOMED: &str = "com.apple.biomed";
// On V54 the IndexAgent Mach service belongs to searchd. The similarly
// named process instead serves spotlight.userfs.
const SEARCHD: &str = "com.apple.searchd";
// This is mediaremoted's sole com.apple.intelligentroutingd.xpc.media
// provider on V54. Its stock job already uses on-demand, pressured exit.
const INTELLIGENTROUTINGD: &str = "com.apple.intelligentroutingd";
const RESTORE_ONCE: &[&str] = &[RAPPORTD, DEVICEACCESSD, COREDUETD, BIOMED, SEARCHD, INTELLIGENTROUTINGD];
const PASSD: &str = "com.apple.passd";
const FINANCED: &str = "com.apple.financed";
const STOREFRONT: &[&str] = &[
    "com.apple.appleaccountd",
    "com.apple.appleidsetupd",
    "com.apple.akd",
    "com.apple.amsaccountsd",
    "com.apple.appstored",
    "com.apple.itunesstored",
];

fn native_on_demand_services() -> Vec<&'static str> {
    [DUETEXPERTD, MOBILEASSETD, WIFIP2PD, PASSD, FINANCED]
        .into_iter()
        .chain(RESTORE_ONCE.iter().copied())
        .chain(STOREFRONT.iter().copied())
        .collect()
}
const COMMCENTER: &str = "com.apple.CommCenter";
const COMMCENTER_MOBILE_HELPER: &str = "com.apple.CommCenterMobileHelper";
const CALLSERVICESD: &str = "com.apple.telephonyutilities.callservicesd";
const CELLULAR_DISABLED_LABELS: &[&str] = &[COMMCENTER, COMMCENTER_MOBILE_HELPER, CALLSERVICESD];

pub(crate) const LAUNCHD_DISABLED_LABELS: &[&str] = &[
    // Absent SEP DRM, IOWatchdog, NVMe panic dump, CoreDevice TCP pairing, Neural Engine, SEP PRNG reseed.
    "com.apple.fairplayd.H2",
    "com.apple.watchdogd",
    "com.apple.DumpPanic",
    "com.apple.dt.remotepairingdeviced",
    "com.apple.aned",
    "com.apple.prngseedd",
    // Apple Watch / Vision / companion sync (includes crash-looping replicatord).
    "com.apple.nanoprefsyncd.2",
    "com.apple.wcd",
    "com.apple.pairedsyncd",
    "com.apple.bulletindistributord",
    "com.apple.brook.brookcompaniond",
    "com.apple.nanophone",
    "com.apple.magicswitchd.companion",
    "com.apple.companioninferenceserviced",
    "com.apple.replicatord",
    "com.apple.nanotimekitcompaniond",
    "com.apple.watchpresenced",
    "com.apple.visioncompaniond",
    // Hearing accessibility (Live Listen, hearing modes of AirPods and hearing devices): heard
    // talks to audioaccessoryd's com.apple.HearingModeService (cloudpaird, pruned below, which
    // without Bluetooth spins itself), reconnecting without pause while it is missing, and holds
    // launchd and itself busy and the interface stalled.
    "com.apple.accessibility.heard",
    // Hardware / firmware / accessory / UWB / NFC / camera ISP updaters absent on Android.
    "com.apple.iomfb_bics_daemon",
    "com.apple.iomfb_fdr_loader",
    "com.apple.mtmergeprops",
    "com.apple.batterytrapd",
    "com.apple.peakpowermanagerd",
    "com.apple.accessoryupdaterd",
    "com.apple.driverkitd",
    "com.apple.appleh13camerad",
    "com.apple.dietappleh13camerad",
    "com.apple.uarpassetmanagerd",
    "com.apple.uarpd",
    "com.apple.uarphidd",
    "com.apple.uarppersonalizationd",
    "com.apple.usbsmartcardreaderd",
    "com.apple.retimerd",
    "com.apple.ioupsd",
    "com.apple.wifiFirmwareLoader",
    "com.apple.corerepaird",
    "com.apple.sensorkitd",
    "com.apple.SensorKitALSHelper",
    "com.apple.facemetricsd",
    "com.apple.nearbyd",
    "com.apple.wirelessinsightsd",
    "com.apple.accessoryd",
    "com.apple.caraccessoryd",
    "com.apple.dockaccessoryd",
    "com.apple.nfcd",
    // OTA / crash reporters / daemons that immediately brk on unsupported host features.
    "com.apple.OTACrashCopier",
    "com.apple.mobile.softwareupdated",
    "com.apple.DumpBasebandCrash",
    "com.apple.terminusd",
    // Pure telemetry, analytics, and diagnostic uploaders.
    "com.apple.osanalytics.osanalyticshelper",
    "com.apple.osanalytics.osanalyticshelper.agent",
    "com.apple.analyticsagent",
    "com.apple.audioanalyticsd",
    "com.apple.ecosystemanalyticsd",
    "com.apple.geoanalyticsd",
    "com.apple.inputanalyticsd",
    "com.apple.wifianalyticsd",
    "com.apple.cloudtelemetryd",
    "com.apple.hangtelemetryd",
    "com.apple.libsqlite3.dbtelemetryd",
    "com.apple.usbctelemetryd",
    "com.apple.rtcreportingd",
    "com.apple.diagnosticspushd",
    "com.apple.logd_reporter",
    "com.apple.signpost.signpost_reporter",
    "com.apple.systemstats.microstackshot_periodic",
    "com.apple.nand.aspcarry",
    "com.apple.proactiveeventtrackerd",
    "com.apple.Maps.geocorrectiond",
    "com.apple.ap.adprivacyd",
    // Background Duet / proactive / AI / Fitness+ schedulers that trigger boot storms.
    "com.apple.contextstored",
    "com.apple.suggestd",
    "com.apple.siriknowledged",
    "com.apple.modelcatalogd",
    "com.apple.modelmanagerd",
    "com.apple.visualintelligenced",
    "com.apple.spotlightknowledged",
    "com.apple.spotlightknowledged.updater",
    "com.apple.parsecd",
    "com.apple.triald",
    "com.apple.fitcore",
    "com.apple.fitcore.session",
    "com.apple.activityawardsd",
    "com.apple.activitysharingd",
    // HomeKit / Thread.
    "com.apple.homed",
    "com.apple.ThreadCommissionerService",
    // Siri / Speech / AI / MicroLocation / AppIntents.
    "com.apple.sirittsd",
    "com.apple.corespeechd",
    "com.apple.generativeexperiencesd",
    "com.apple.ospredictiond",
    "com.apple.milod",
    // Cellular / Telephony / FaceTime / iMessage / Voicemail.
    COMMCENTER,
    COMMCENTER_MOBILE_HELPER,
    CALLSERVICESD,
    "com.apple.callverificationd",
    "com.apple.voicemail.vmd",
    "com.apple.identityservicesd",
    "com.apple.imagent",
    "com.apple.transparencyd",
    "com.apple.StatusKitAgent",
    "com.apple.sociallayerd",
    "com.apple.cmfsyncagent",
    // iCloud / Push / Apple ID / Store / TV / Books / GameCenter / Wallet / Finance.
    "com.apple.cloudd",
    "com.apple.apsd",
    "com.apple.syncdefaultsd",
    "com.apple.backupd",
    "com.apple.cdpd",
    "com.apple.ind",
    "com.apple.followupd",
    "com.apple.ndoagent",
    "com.apple.devicecheckd",
    "com.apple.adid",
    "com.apple.amsengagementd",
    "com.apple.bookassetd",
    "com.apple.jetpackassetd",
    "com.apple.watchlistd",
    "com.apple.videosubscriptionsd",
    "com.apple.gamed",
    "com.apple.gamepolicyd",
    "com.apple.seserviced",
    "com.apple.frauddefensed",
    // Routine / Find My / Maps Push / Health.
    "com.apple.routined",
    "com.apple.Maps.mapspushd",
    "com.apple.findmy.findmylocated",
    "com.apple.icloud.findmydeviced",
    "com.apple.icloud.searchpartyd",
    "com.apple.healthd",
    // Screen Time / Family Controls / MDM / Device Configuration.
    "com.apple.ScreenTimeAgent",
    "com.apple.ScreenTimeSettingsAgent",
    "com.apple.UsageTrackingAgent",
    "com.apple.FamilyControlsAgent",
    "com.apple.ManagedSettingsAgent",
    "com.apple.familycircled",
    "com.apple.askpermissiond",
    "com.apple.dmd",
    "com.apple.deviceconfigurationd",
    "com.apple.DeviceConfigurationAgent",
    "com.apple.appmanagedfeaturesd",
    // Continuity / CarPlay / External Accessories / OTA Assets / Telemetry / Indexers.
    "com.apple.cloudpaird",
    "com.apple.coreservices.useractivityd",
    "com.apple.carkitd",
    "com.apple.MobileInternetSharing",
    "com.apple.analyticsd",
    "com.apple.privacyaccountingd",
    "com.apple.batteryintelligenced",
    "com.apple.powerexperienced",
    "com.apple.ctkd",
    "com.apple.remoted",
    "com.apple.centaurid",
    "com.apple.networkserviceproxy",
    "com.apple.symptomsd",
    "com.apple.pfd",
    "com.apple.mediaanalysisd",
    // Widgets / Spotlight / Accessibility / Background indexers.
    "com.apple.AccessibilityUIServer",
    "com.apple.accessibility.axassetsd",
    "com.apple.corespotlightservice",
    "com.apple.spotlight.IndexAgent",
    "com.apple.siriappintentsd",
    "com.apple.remoteappintentsd",
    "com.apple.contacts.postersyncd",
    "com.apple.contacts.donation-agent",
    "com.apple.assetsd.nebulad",
];

// com.apple.siriactionsd, com.apple.linkd: App Intents. A Control widget's extension makes
// its control's action (LaunchAppIntent, LaunchCalculatorOpenIntent, StartTimerControlIntent,
// BarcodeScannerIntent) a CHSIntentReference, and VoiceShortcutClient asks siriactionsd
// (com.apple.siri.VoiceShortcuts.xpc) and linkd (com.apple.linkd.autoShortcut) for it.
// With both disabled the connection is invalidated, the reference is nil and the extension
// stops: "WidgetKit/ControlAction.swift:58: Fatal error: Can't create CHSIntentReference
// from LaunchAppIntent: nilError", three rounds of every Control widget at each boot
// (issues #703, #959). Both start only when asked for.
pub const LAUNCHD_REENABLED_LABELS: &[&str] = &[
    // PosterBoard waits for com.apple.proactive.FaceSuggestions.xpc in Add New Wallpaper.
    DUETEXPERTD,
    // DuetExpertCenterAsset requests its data vault through MobileAsset before serving suggestions.
    MOBILEASSETD,
    // Native AirDrop needs the stock AWDL client. The radio capability is decided by the runtime.
    WIFIP2PD,
    // PassbookWidgetsExtension-iPhone uses PKPassLibrary, PKAccountService and FinanceKitUI's
    // WalletCardsBalanceWidget. Keep their stock Mach services available on demand.
    PASSD,
    FINANCED,
    "com.apple.bluetoothuserd",
    "com.apple.videocodecd",
    "com.apple.nanoregistryd",
    "com.apple.nanoregistrylaunchd",
    "com.apple.dasd",
    "com.apple.assistantd",
    "com.apple.chronod",
    "com.apple.locationd",
    "com.apple.mobile.lockdown",
    "com.apple.sharingd",
    "com.apple.donotdisturbd",
    "com.apple.liveactivitiesd",
    "com.apple.photoanalysisd",
    "com.apple.siriactionsd",
    "com.apple.linkd",
];

const LAUNCHD_EAGER_LABELS: &[&str] = &["com.apple.chronod"];

pub(crate) const LAUNCHD_CORE_KEEP_LABELS: &[&str] = &[
    "com.apple.SpringBoard",
    "com.apple.backboardd",
    "com.apple.runningboardd",
    "com.apple.logd",
    "com.apple.UserEventAgent-System",
    "com.apple.containermanagerd",
    "com.apple.configd",
    "com.apple.distnoted.xpc.daemon",
    "com.apple.fseventsd",
    "com.apple.mobile.keybagd",
    "com.apple.mobile.usermanagerd",
    "com.apple.MobileFileIntegrity",
    "com.apple.powerd",
    "com.apple.powerexceptionsd",
    "com.apple.timed",
    "com.apple.syslogd",
    "com.apple.securityd",
    "com.apple.tccd",
    "com.apple.trustd",
    "com.apple.notifyd",
    "com.apple.cfprefsd.xpc.daemon.system",
    "com.apple.lsd",
    "com.apple.mDNSResponder.reloaded",
    "com.apple.audiomxd",
    "com.apple.iconservices.iconservicesagent",
    "com.apple.pluginkit.pkd",
    "com.apple.fonts.fontservicesd",
    "com.apple.filesystems.apfs_iosd",
    "com.apple.ClarityBoard",
    "com.apple.checkerboard",
    "com.apple.devicerecoveryassistant",
    "com.apple.dhcp6d",
    "com.apple.sntpd",
    "com.apple.bluetoothd",
    "com.apple.wifid",
    "com.apple.WirelessRadioManager",
    "com.apple.PerfPowerServices",
    "com.apple.seld",
    "com.apple.aonsensed",
    "dev.idroid.installd",
];

const WATCH_KEEP_LABELS: &[&str] = &["com.apple.Carousel"];

const WATCH_OWN_LABELS: &[&str] = &[
    "com.apple.nanoprefsyncd.2",
    "com.apple.wcd",
    "com.apple.pairedsyncd",
    "com.apple.bulletindistributord",
    "com.apple.nanophone",
    "com.apple.companioninferenceserviced",
    "com.apple.nanotimekitcompaniond",
    "com.apple.watchpresenced",
];

const WATCH_DISABLED_LABELS: &[&str] =
    &["com.apple.healthlited", "com.apple.locationd", DUETEXPERTD, MOBILEASSETD, WIFIP2PD, PASSD, FINANCED];

pub(crate) const LAUNCHD_DISABLED_APP_EXTENSIONS: &[&str] = &[];

pub fn prune_launchd_cache(root: &Path) -> Result<()> {
    let xpc_dir = root.join("System/Library/xpc");
    let cache_path = xpc_dir.join("launchd.plist");
    let orig_path = xpc_dir.join("launchd.plist.orig");
    let stamp_path = xpc_dir.join(".launchd.pruned");
    if fs::metadata(&cache_path).is_err_and(|err| err.kind() == ErrorKind::NotFound) {
        return Ok(());
    }
    match fs::metadata(&orig_path) {
        Ok(_) => {
            if let Ok(stamp) = read_file(&stamp_path) {
                if stamp == LAUNCHD_PRUNE_VERSION {
                    return Ok(());
                }
                if matches!(
                    stamp.as_slice(),
                    LAUNCHD_PREVIOUS_VERSION | b"p1-2-v17\n" | b"p1-2-v16\n" | b"p1-2-v15\n" | b"p1-2-v14\n"
                ) {
                    // Restore missing stock services without rebuilding locally customized caches.
                    if !is_watch(root) {
                        restore_pruned_jobs(root, false)?;
                    }
                    return write_file_atomic(stamp_path, LAUNCHD_PRUNE_VERSION);
                }
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let raw = read_file(&cache_path).map_err(|err| err.wrap("read launchd.plist"))?;
            let tmp = xpc_dir.join("launchd.plist.orig.tmp");
            write_file(&tmp, &raw, 0o644).map_err(|err| err.wrap("backup launchd.plist"))?;
            if let Err(err) = rename(&tmp, &orig_path) {
                let _ = remove(tmp);
                return Err(err.wrap("commit launchd.plist.orig"));
            }
        }
        Err(err) => return Err(path_err("stat", &orig_path)(err)),
    }

    let raw = read_file(&orig_path).map_err(|err| err.wrap("read launchd.plist.orig"))?;
    let mut doc = parse_launchd_doc(&raw)?;
    let watch = is_watch(root);
    prune_launchd_doc_for(&mut doc, watch);
    if !watch {
        if let Some(daemons) = doc.get_mut("LaunchDaemons").and_then(Value::as_dictionary_mut) {
            own_jobs(root, daemons);
        }
    }
    write_launchd_doc(&cache_path, doc)?;
    write_file_atomic(stamp_path, LAUNCHD_PRUNE_VERSION)
}

pub fn product_name(root: &Path) -> String {
    read_file(root.join("System/Library/CoreServices/SystemVersion.plist"))
        .and_then(|raw| unmarshal(&raw))
        .map(|version| str_field(&version, "ProductName"))
        .unwrap_or_default()
}

pub fn is_watch(root: &Path) -> bool {
    product_name(root) == "Watch OS"
}

pub fn is_mac(root: &Path) -> bool {
    product_name(root) == "macOS"
}

pub(crate) fn reenabled_storefront(watch: bool) -> &'static [&'static str] {
    if watch {
        &[]
    } else {
        STOREFRONT
    }
}

pub fn disabled_labels(watch: bool) -> Vec<&'static str> {
    if !watch {
        return LAUNCHD_DISABLED_LABELS.to_vec();
    }
    LAUNCHD_DISABLED_LABELS
        .iter()
        .copied()
        .filter(|label| !WATCH_OWN_LABELS.contains(label))
        .chain(WATCH_DISABLED_LABELS.iter().copied())
        .chain(RESTORE_ONCE.iter().copied())
        .chain(STOREFRONT.iter().copied())
        .collect()
}

/// Refresh the native iPhone launchd policy for the staged session configuration.
pub fn sync_ikernel_daemons(root: &Path, native_cellular: bool) -> Result<()> {
    let db = root.join("private/var/db/com.apple.xpc.launchd");
    crate::data::disable_daemons(&db, false)?;

    // A root prepared by fwprep may have had these job definitions pruned from its cache.
    restore_pruned_jobs(root, native_cellular)?;
    if !native_cellular {
        return Ok(());
    }
    let path = db.join("disabled.plist");
    let mut disabled =
        unmarshal(&read_file(&path)?)?.into_dictionary().ok_or_else(|| errorf!("disabled.plist has no dictionary"))?;
    for label in CELLULAR_DISABLED_LABELS {
        disabled.remove(label);
    }
    write_file_atomic(path, &marshal_xml_indent(&Value::Dictionary(disabled))?)
}

// Older fwprep removed the job and wrote a true override. Clear that override only
// when restoring the missing job, so later syncs respect a user's launchctl choice.
fn clear_pruned_disables(root: &Path, restored: &[&str]) -> Result<()> {
    if restored.is_empty() {
        return Ok(());
    }
    let path = root.join("private/var/db/com.apple.xpc.launchd/disabled.plist");
    let raw = match read_file(&path) {
        Ok(raw) => raw,
        Err(err) if err.is_not_exist() => return Ok(()),
        Err(err) => return Err(err),
    };
    let mut disabled = unmarshal(&raw)?.into_dictionary().ok_or_else(|| errorf!("disabled.plist has no dictionary"))?;
    let old_len = disabled.len();
    for &label in restored {
        if disabled.get(label).and_then(Value::as_boolean) == Some(true) {
            disabled.remove(label);
        }
    }
    if disabled.len() != old_len {
        write_file_atomic(path, &marshal_xml_indent(&Value::Dictionary(disabled))?)?;
    }
    Ok(())
}

/// Recover missing stock jobs on an existing root without reapplying the full
/// first-install disable policy or overwriting later explicit user choices.
pub fn restore_pruned_jobs(root: &Path, native_cellular: bool) -> Result<()> {
    let xpc = root.join("System/Library/xpc");
    let cache = xpc.join("launchd.plist");
    let original = xpc.join("launchd.plist.orig");
    let on_demand = native_on_demand_services();
    if cache.is_file() && original.is_file() {
        let mut current = parse_launchd_doc(&read_file(&cache)?)?;
        let mut stock = parse_launchd_doc(&read_file(original)?)?;
        let jobs = current
            .get_mut("LaunchDaemons")
            .and_then(Value::as_dictionary_mut)
            .ok_or_else(|| errorf!("launchd.plist has no LaunchDaemons"))?;
        let stock_jobs = stock
            .remove("LaunchDaemons")
            .and_then(Value::into_dictionary)
            .ok_or_else(|| errorf!("launchd.plist.orig has no LaunchDaemons"))?;
        let mut changed = false;
        let mut overrides = Vec::new();
        for (key, mut job) in stock_jobs {
            let Some(spec) = job.as_dictionary_mut() else { continue };
            let Some(label) = spec.get("Label").and_then(Value::as_string) else { continue };
            let old_override = RESTORE_ONCE.iter().copied().find(|&old| old == label);
            // Leave the radio's normal boot triggers intact. CallKit only needs
            // the stock Mach listeners when a client asks for a call service.
            if on_demand.contains(&label) || (native_cellular && label == CALLSERVICESD) {
                make_on_demand(spec);
            } else if !native_cellular || !CELLULAR_DISABLED_LABELS.contains(&label) {
                continue;
            }
            if !jobs.contains_key(&key) {
                if let Some(restored) = old_override {
                    overrides.push(restored);
                }
                jobs.insert(key, job);
                changed = true;
            }
        }
        if changed {
            clear_pruned_disables(root, &overrides)?;
            write_launchd_doc(&cache, current)?;
        }
    }
    Ok(())
}

fn make_on_demand(job: &mut Dictionary) {
    job.remove("RunAtLoad");
    job.remove("KeepAlive");
    job.remove("LaunchEvents");
}

pub fn prune_launchd_doc(doc: &mut Dictionary) {
    prune_launchd_doc_for(doc, false);
}

pub fn prune_launchd_doc_for(doc: &mut Dictionary, watch: bool) {
    if let Some(daemons) = doc.get_mut("LaunchDaemons").and_then(Value::as_dictionary_mut) {
        let disabled: HashSet<_> = disabled_labels(watch).into_iter().collect();
        let mut remove = Vec::new();
        for (key, job) in daemons.iter_mut().filter_map(|(key, val)| Some((key, val.as_dictionary_mut()?))) {
            let label = job.get("Label").and_then(Value::as_string).unwrap_or_default();
            if LAUNCHD_CORE_KEEP_LABELS.contains(&label)
                || LAUNCHD_EAGER_LABELS.contains(&label)
                || (watch && WATCH_KEEP_LABELS.contains(&label))
            {
                continue;
            }
            if disabled.contains(label) {
                remove.push(key.clone());
                continue;
            }
            // Keep MachServices so user-facing services can start on demand.
            make_on_demand(job);
        }
        for key in remove {
            daemons.remove(&key);
        }
    }
    if let Some(extensions) = doc.get_mut("AppExtensions").and_then(Value::as_dictionary_mut) {
        for key in LAUNCHD_DISABLED_APP_EXTENSIONS {
            extensions.remove(key);
        }
    }
}

const INSTALLER_JOB_KEY: &str = "/System/Library/LaunchDaemons/dev.idroid.installd.plist";
const DNS_JOB_KEY: &str = "/System/Library/LaunchDaemons/dev.idroid.dns.plist";
const MDNS_JOB_KEY: &str = "/System/Library/LaunchDaemons/com.apple.mDNSResponder.plist";
/// Dispatch queue label in the UDP-only helper. Earlier binaries require a Mach listener at startup.
pub const DNS_UDP_MARKER: &str = "dev.idroid.dns.udp.oneios.v1";

/// A UDP-only helper cannot service the DNS-SD Mach API. Fail the staged update if
/// its matching stock listener or the loopback helper job is missing or ambiguous.
pub fn validate_native_dns(cache: &Path) -> Result<()> {
    let doc = parse_launchd_doc(&read_file(cache)?)?;
    let jobs = doc
        .get("LaunchDaemons")
        .and_then(Value::as_dictionary)
        .ok_or_else(|| errorf!("launchd.plist has no LaunchDaemons"))?;
    let mut owners = jobs.iter().filter(|(_, job)| {
        job.as_dictionary()
            .and_then(|job| job.get("MachServices"))
            .and_then(Value::as_dictionary)
            .and_then(|s| s.get("com.apple.dnssd.service"))
            .is_some_and(|v| v.as_boolean() != Some(false))
    });
    if !jobs.contains_key(DNS_JOB_KEY)
        || owners.next().map(|(key, _)| key.as_str()) != Some(MDNS_JOB_KEY)
        || owners.next().is_some()
    {
        return Err(errorf!("expected the UDP helper and a single DNS-SD Mach listener on mDNSResponder"));
    }
    Ok(())
}

fn installer_job() -> Value {
    dict([
        ("Label", s("dev.idroid.installd")),
        ("ProgramArguments", strs(&["/usr/libexec/idroid-installd"])),
        ("UserName", s("root")),
        ("RunAtLoad", b(true)),
        ("KeepAlive", b(true)),
        ("ProcessType", s("Background")),
    ])
}

fn parse_launchd_doc(raw: &[u8]) -> Result<Dictionary> {
    unmarshal(raw)
        .and_then(|val| val.into_dictionary().ok_or_else(|| errorf!("expected a dictionary")))
        .map_err(|err| err.wrap("unmarshal launchd.plist"))
}

fn write_launchd_doc(path: &Path, doc: Dictionary) -> Result<()> {
    let out = marshal_binary(&Value::Dictionary(doc)).map_err(|err| err.wrap("marshal launchd.plist"))?;
    write_file_atomic(path, &out).map_err(|err| err.wrap("write launchd.plist"))
}

pub fn ensure_own_jobs(root: &Path) -> Result<()> {
    if is_watch(root) {
        return Ok(());
    }
    let cache_path = root.join("System/Library/xpc/launchd.plist");
    let raw = match read_file(&cache_path) {
        Ok(raw) => raw,
        Err(err) if err.is_not_exist() => return Ok(()),
        Err(err) => return Err(err.wrap("read launchd.plist")),
    };
    let mut doc = parse_launchd_doc(&raw)?;
    let daemons = doc
        .get_mut("LaunchDaemons")
        .and_then(Value::as_dictionary_mut)
        .ok_or_else(|| errorf!("launchd.plist has no LaunchDaemons"))?;
    if own_jobs(root, daemons) {
        write_launchd_doc(&cache_path, doc)?;
    }
    Ok(())
}

fn own_jobs(root: &Path, daemons: &mut Dictionary) -> bool {
    let installer = installer_job();
    let mut changed = daemons.get(INSTALLER_JOB_KEY) != Some(&installer);
    daemons.insert(INSTALLER_JOB_KEY.into(), installer);
    let old_dns_job = daemons.get(DNS_JOB_KEY).cloned();
    let Some(services) = daemons
        .get_mut(MDNS_JOB_KEY)
        .and_then(Value::as_dictionary_mut)
        .and_then(|mdns| mdns.get_mut("MachServices"))
        .and_then(Value::as_dictionary_mut)
    else {
        return changed;
    };
    const SERVICE: &str = "com.apple.dnssd.service";
    match fs::read(root.join("usr/libexec/idroid-dns")) {
        Ok(binary) => {
            let mut job = dict([
                ("Label", s("dev.idroid.dns")),
                ("ProgramArguments", strs(&["/usr/libexec/idroid-dns"])),
                ("UserName", s("mobile")),
                ("RunAtLoad", b(true)),
                ("KeepAlive", b(true)),
            ]);
            // Both DNS-SD transports must see the same scoped mDNS records. The bridge
            // publishes only loopback unicast DNS. Restore the V54 stock boolean on
            // previously prepared roots without touching other listeners or sockets.
            if binary.windows(DNS_UDP_MARKER.len()).any(|w| w == DNS_UDP_MARKER.as_bytes()) {
                if !services.contains_key(SERVICE) {
                    services.insert(SERVICE.into(), b(true));
                    changed = true;
                }
            } else {
                // Legacy helper still checks in for this name. Keep it paired with
                // its original job until the binary and launchd cache upgrade together.
                job.as_dictionary_mut().unwrap().insert("MachServices".into(), dict([(SERVICE, b(true))]));
                changed |= services.remove(SERVICE).is_some();
            }
            changed |= old_dns_job.as_ref() != Some(&job);
            daemons.insert(DNS_JOB_KEY.into(), job);
        }
        Err(err) if err.kind() == ErrorKind::NotFound && old_dns_job.is_some() => {
            if !services.contains_key(SERVICE) {
                services.insert(SERVICE.into(), b(true));
            }
            daemons.remove(DNS_JOB_KEY);
            changed = true;
        }
        Err(_) => {}
    }
    changed
}

pub fn job_cmd(args: &[String]) -> Result<()> {
    let mut flags = FlagSet::new("job");
    flags.string("root", "", "the root");
    flags.parse(args)?;
    let root = flags.get_str("root");
    if root.is_empty() || flags.narg() != 0 {
        return Err(Error::Usage);
    }
    let root = Path::new(&root);
    // macOS has its own offline launchd pruning (prune_mac_launchd) and no iOS guest daemons,
    // so `fwprep job` refreshes macOS launchd pruning and shared-cache patches for older roots.
    if is_mac(root) {
        crate::macos::refresh_mac_launchd(root)?;
        return crate::cache::refresh_mac_cache_patches(root);
    }
    crate::data::disable_daemons(&root.join("private/var/db/com.apple.xpc.launchd"), is_watch(root))?;
    prune_launchd_cache(root)?;
    crate::cache::refresh_watch_cache_patches(root)?;
    ensure_own_jobs(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::disable_daemons;
    #[test]
    fn stock_store_services_migrate_on_demand_without_enabling_drm_or_cloud() {
        let tmp = TempDir::new();
        let root = tmp.path();
        let xpc = root.join("System/Library/xpc");
        let db = root.join("private/var/db/com.apple.xpc.launchd");
        fs::create_dir_all(&xpc).unwrap();
        fs::create_dir_all(&db).unwrap();
        let mut stock = Dictionary::new();
        let mut flags = Dictionary::new();
        for &label in STOREFRONT {
            assert!(disabled_labels(true).contains(&label));
            flags.insert(label.into(), b(true));
            stock.insert(
                label.into(),
                dict([
                    ("Label", s(label)),
                    ("MachServices", dict([(label, b(true))])),
                    ("KeepAlive", b(true)),
                    ("RunAtLoad", b(true)),
                ]),
            );
        }
        write_plist(db.join("disabled.plist"), &Value::Dictionary(flags)).unwrap();
        let stock = dict([("LaunchDaemons", Value::Dictionary(stock))]);
        write_plist(xpc.join("launchd.plist.orig"), &stock).unwrap();
        write_plist(xpc.join("launchd.plist"), &dict([("LaunchDaemons", dict([]))])).unwrap();
        let mut fresh = stock.into_dictionary().unwrap();
        prune_launchd_doc(&mut fresh);
        sync_ikernel_daemons(root, false).unwrap();
        let jobs = parse_launchd_doc(&fs::read(xpc.join("launchd.plist")).unwrap()).unwrap();
        assert_eq!(jobs, fresh);
        let disabled = unmarshal(&fs::read(db.join("disabled.plist")).unwrap()).unwrap().into_dictionary().unwrap();
        for &label in STOREFRONT {
            assert!(!disabled.contains_key(label));
            assert_eq!(
                jobs["LaunchDaemons"].as_dictionary().unwrap().get(label),
                Some(&dict([("Label", s(label)), ("MachServices", dict([(label, b(true))]))]))
            );
        }
        for label in ["com.apple.fairplayd.H2", "com.apple.cloudd"] {
            assert_eq!(disabled.get(label), Some(&b(true)));
        }
    }

    use crate::plistx::{marshal_xml_indent, write_plist};
    use crate::util::testutil::TempDir;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, SystemTime};

    #[test]
    fn passbook_widget_keeps_stock_mach_services_on_fresh_and_existing_iphones() {
        let services = [
            ("com.apple.passd", "com.apple.passd.library"),
            ("com.apple.financed", "com.apple.financed.service.store"),
        ];
        let mut stock = Dictionary::new();
        let mut expected = Dictionary::new();
        let mut disabled = Dictionary::new();
        for (label, service) in services {
            let key = format!("/System/Library/LaunchDaemons/{label}.plist");
            let mut job =
                dict([("Label", s(label)), ("MachServices", dict([(service, b(true))])), ("UserName", s("mobile"))]);
            expected.insert(key.clone(), job.clone());
            job.as_dictionary_mut().unwrap().insert("LaunchEvents".into(), dict([]));
            stock.insert(key, job);
            disabled.insert(label.into(), b(true));
        }
        let original = dict([("LaunchDaemons", Value::Dictionary(stock))]);
        let mut fresh = original.as_dictionary().unwrap().clone();
        prune_launchd_doc(&mut fresh);
        assert_eq!(fresh["LaunchDaemons"].as_dictionary().unwrap(), &expected);
        let mut watch = original.as_dictionary().unwrap().clone();
        prune_launchd_doc_for(&mut watch, true);
        assert!(watch["LaunchDaemons"].as_dictionary().unwrap().is_empty());

        for sync in [true, false] {
            let tmp = TempDir::new();
            let root = tmp.path();
            let xpc = root.join("System/Library/xpc");
            let db = root.join("private/var/db/com.apple.xpc.launchd");
            fs::create_dir_all(&xpc).unwrap();
            fs::create_dir_all(&db).unwrap();
            write_plist(xpc.join("launchd.plist.orig"), &original).unwrap();
            let cache = xpc.join("launchd.plist");
            write_plist(&cache, &dict([("LaunchDaemons", dict([]))])).unwrap();
            fs::write(xpc.join(".launchd.pruned"), b"p1-2-v16\n").unwrap();
            let flags = db.join("disabled.plist");
            write_plist(&flags, &Value::Dictionary(disabled.clone())).unwrap();
            if sync {
                sync_ikernel_daemons(root, false).unwrap();
            } else {
                job_cmd(&["-root".into(), root.to_string_lossy().into_owned()]).unwrap();
            }
            // The offline job command also installs the native installer job.
            let migrated = parse_launchd_doc(&fs::read(cache).unwrap()).unwrap();
            let jobs = migrated["LaunchDaemons"].as_dictionary().unwrap();
            for (key, job) in &expected {
                assert_eq!(jobs.get(key), Some(job));
            }
            let flags = unmarshal(&fs::read(flags).unwrap()).unwrap().into_dictionary().unwrap();
            for (label, _) in services {
                assert!(!flags.contains_key(label));
            }
            for label in ["com.apple.nfcd", "com.apple.seserviced", "com.apple.frauddefensed"] {
                assert_eq!(flags.get(label), Some(&b(true)));
            }
        }
    }

    #[test]
    fn wallpaper_face_suggestions_survives_pruning_and_migrates_without_cellular() {
        let dir = TempDir::new();
        let root = dir.path();
        let db = root.join("private/var/db/com.apple.xpc.launchd");
        let xpc = root.join("System/Library/xpc");
        fs::create_dir_all(&db).unwrap();
        fs::create_dir_all(&xpc).unwrap();
        let path = db.join("disabled.plist");
        write_plist(&path, &dict([(DUETEXPERTD, b(true)), (MOBILEASSETD, b(true))])).unwrap();
        let services = dict([("com.apple.proactive.FaceSuggestions.xpc", b(true))]);
        let job = dict([
            ("Label", s(DUETEXPERTD)),
            ("MachServices", services.clone()),
            ("RunAtLoad", b(true)),
            ("KeepAlive", b(true)),
            ("LaunchEvents", dict([])),
        ]);
        let assets = dict([("com.apple.mobileassetd", b(true))]);
        let asset_job = dict([("Label", s(MOBILEASSETD)), ("MachServices", assets.clone()), ("RunAtLoad", b(true))]);
        let stock = dict([("LaunchDaemons", dict([("duet.plist", job), ("assets.plist", asset_job)]))]);
        write_plist(xpc.join("launchd.plist.orig"), &stock).unwrap();
        let cache = xpc.join("launchd.plist");
        write_plist(&cache, &dict([("LaunchDaemons", dict([]))])).unwrap();
        let mut fresh = stock.into_dictionary().unwrap();
        prune_launchd_doc(&mut fresh);
        assert_eq!(
            fresh["LaunchDaemons"].as_dictionary().unwrap()["duet.plist"],
            dict([("Label", s(DUETEXPERTD)), ("MachServices", services)])
        );
        assert_eq!(
            fresh["LaunchDaemons"].as_dictionary().unwrap()["assets.plist"],
            dict([("Label", s(MOBILEASSETD)), ("MachServices", assets)])
        );
        for cellular in [false, true, false] {
            sync_ikernel_daemons(root, cellular).unwrap();
            let disabled = unmarshal(&fs::read(&path).unwrap()).unwrap().into_dictionary().unwrap();
            assert!([DUETEXPERTD, MOBILEASSETD].iter().all(|label| !disabled.contains_key(*label)));
            assert_eq!(parse_launchd_doc(&fs::read(&cache).unwrap()).unwrap(), fresh);
        }
        assert!([DUETEXPERTD, MOBILEASSETD].iter().all(|label| disabled_labels(true).contains(label)));
    }

    #[test]
    fn stock_listeners_are_on_demand_and_respect_later_disables() {
        for (label, service) in [
            (RAPPORTD, "com.apple.PairingManager"),
            (DEVICEACCESSD, "com.apple.DeviceAccess.xpc"),
            (COREDUETD, "com.apple.coreduetd.context"),
            (BIOMED, "com.apple.biome.access.user"),
            (SEARCHD, "com.apple.spotlight.IndexAgent"),
        ] {
            check_on_demand_migration(label, service, b"p1-2-v17\n");
        }
    }

    #[test]
    fn media_route_listener_survives_pruning_and_migrates_existing_roots() {
        for stamp in [b"p1-2-v17\n", b"p1-2-v18\n"] {
            check_on_demand_migration(
                "com.apple.intelligentroutingd",
                "com.apple.intelligentroutingd.xpc.media",
                stamp,
            );
        }
    }

    fn check_on_demand_migration(label: &str, service: &str, stamp: &[u8]) {
        let path = format!("/System/Library/LaunchDaemons/{label}.plist");
        let job = path.as_str();
        let listeners = dict([(service, b(true)), ("com.apple.other.listener", dict([("HideUntilCheckIn", b(true))]))]);
        let expected = dict([("Label", s(label)), ("MachServices", listeners), ("UserName", s("mobile"))]);
        let mut eager = expected.clone();
        let spec = eager.as_dictionary_mut().unwrap();
        spec.insert("KeepAlive".into(), b(true));
        spec.insert("RunAtLoad".into(), b(true));
        spec.insert("LaunchEvents".into(), dict([]));
        let stock = dict([("LaunchDaemons", dict([(job, eager)]))]);
        let mut fresh = stock.as_dictionary().unwrap().clone();
        prune_launchd_doc(&mut fresh);
        assert_eq!(fresh["LaunchDaemons"].as_dictionary().unwrap().get(job), Some(&expected));
        assert!(!disabled_labels(false).contains(&label));
        assert!(disabled_labels(false).contains(&"com.apple.cloudpaird"));
        let mut watch = stock.as_dictionary().unwrap().clone();
        prune_launchd_doc_for(&mut watch, true);
        assert!(!watch["LaunchDaemons"].as_dictionary().unwrap().contains_key(job));

        for sync in [None, Some(false), Some(true)] {
            let dir = TempDir::new();
            let root = dir.path();
            let xpc = root.join("System/Library/xpc");
            let db = root.join("private/var/db/com.apple.xpc.launchd");
            fs::create_dir_all(&xpc).unwrap();
            fs::create_dir_all(&db).unwrap();
            let cache = xpc.join("launchd.plist");
            let disabled = db.join("disabled.plist");
            let local = dict([("Label", s("com.example.local")), ("KeepAlive", b(true))]);
            write_plist(&cache, &dict([("LaunchDaemons", dict([("local", local.clone())]))])).unwrap();
            write_plist(xpc.join("launchd.plist.orig"), &stock).unwrap();
            fs::write(xpc.join(".launchd.pruned"), stamp).unwrap();
            let flags = dict([(label, b(true)), ("com.example.disabled", b(true))]);
            write_plist(&disabled, &flags).unwrap();
            if let Some(cellular) = sync {
                sync_ikernel_daemons(root, cellular).unwrap();
            } else {
                job_cmd(&["-root".into(), root.to_string_lossy().into_owned()]).unwrap();
            }
            let doc = parse_launchd_doc(&fs::read(&cache).unwrap()).unwrap();
            let jobs = doc["LaunchDaemons"].as_dictionary().unwrap();
            assert_eq!(jobs.get(job), Some(&expected));
            assert_eq!(jobs.get("local"), Some(&local));
            let migrated = unmarshal(&fs::read(&disabled).unwrap()).unwrap().into_dictionary().unwrap();
            assert!(!migrated.contains_key(label));
            assert_eq!(migrated.get("com.example.disabled"), Some(&b(true)));

            write_plist(&disabled, &flags).unwrap();
            sync_ikernel_daemons(root, sync.unwrap_or(false)).unwrap();
            let after_sync = unmarshal(&fs::read(disabled).unwrap()).unwrap().into_dictionary().unwrap();
            assert_eq!(after_sync.get(label), Some(&b(true)));
        }
    }

    #[test]
    fn wifip2pd_is_on_demand_on_fresh_and_migrated_iphone_roots() {
        const JOB: &str = "/System/Library/LaunchDaemons/com.apple.wifip2pd.plist";
        let services = dict([("com.apple.wifip2pd", b(true))]);
        let stock = dict([(
            "LaunchDaemons",
            dict([(
                JOB,
                dict([
                    ("Label", s(WIFIP2PD)),
                    ("MachServices", services.clone()),
                    ("RunAtLoad", b(true)),
                    ("KeepAlive", b(true)),
                    ("LaunchEvents", dict([])),
                ]),
            )]),
        )]);
        let expected = dict([("Label", s(WIFIP2PD)), ("MachServices", services)]);
        const LOCAL_JOB: &str = "/System/Library/LaunchDaemons/com.example.modified.plist";
        let local = dict([("Label", s("com.example.modified")), ("RunAtLoad", b(true))]);

        let mut fresh = stock.as_dictionary().unwrap().clone();
        prune_launchd_doc(&mut fresh);
        assert_eq!(fresh["LaunchDaemons"].as_dictionary().unwrap().get(JOB), Some(&expected));

        let mut watch = stock.as_dictionary().unwrap().clone();
        prune_launchd_doc_for(&mut watch, true);
        assert!(!watch["LaunchDaemons"].as_dictionary().unwrap().contains_key(JOB));
        assert!(disabled_labels(true).contains(&WIFIP2PD));

        for sync in [true, false] {
            let dir = TempDir::new();
            let root = dir.path();
            let xpc = root.join("System/Library/xpc");
            let db = root.join("private/var/db/com.apple.xpc.launchd");
            fs::create_dir_all(&xpc).unwrap();
            fs::create_dir_all(&db).unwrap();
            let cache = xpc.join("launchd.plist");
            let stamp = xpc.join(".launchd.pruned");
            let disabled = db.join("disabled.plist");
            write_plist(xpc.join("launchd.plist.orig"), &stock).unwrap();
            write_plist(&cache, &dict([("LaunchDaemons", dict([(LOCAL_JOB, local.clone())]))])).unwrap();
            fs::write(&stamp, LAUNCHD_PREVIOUS_VERSION).unwrap();
            write_plist(&disabled, &dict([(WIFIP2PD, b(true)), ("com.example.user-disabled", b(true))])).unwrap();

            if sync {
                sync_ikernel_daemons(root, false).unwrap();
                sync_ikernel_daemons(root, false).unwrap();
            } else {
                job_cmd(&["-root".into(), root.to_string_lossy().into_owned()]).unwrap();
                assert_eq!(fs::read(stamp).unwrap(), LAUNCHD_PRUNE_VERSION);
            }
            let doc = parse_launchd_doc(&fs::read(cache).unwrap()).unwrap();
            let jobs = doc["LaunchDaemons"].as_dictionary().unwrap();
            assert_eq!(jobs.get(JOB), Some(&expected));
            assert_eq!(jobs.get(LOCAL_JOB), Some(&local));
            let flags = unmarshal(&fs::read(disabled).unwrap()).unwrap().into_dictionary().unwrap();
            assert!(!flags.contains_key(WIFIP2PD));
            assert_eq!(flags.get("com.example.user-disabled"), Some(&b(true)));
            assert_eq!(flags.get(COMMCENTER), Some(&b(true)));
        }
    }

    #[test]
    fn test_sync_ikernel_daemons_toggles_cellular_and_restores_pruned_jobs() {
        let dir = TempDir::new();
        let root = dir.path();
        let db = root.join("private/var/db/com.apple.xpc.launchd");
        let xpc = root.join("System/Library/xpc");
        fs::create_dir_all(&db).unwrap();
        fs::create_dir_all(&xpc).unwrap();
        let path = db.join("disabled.plist");
        write_plist(&path, &dict([("com.example.user-disabled", b(true))])).unwrap();
        let stock = dict([(
            "LaunchDaemons",
            dict([
                ("cellular.plist", dict([("Label", s(COMMCENTER)), ("RunAtLoad", b(true))])),
                ("noncellular.plist", dict([("Label", s(COMMCENTER))])),
                ("helper.plist", dict([("Label", s(COMMCENTER_MOBILE_HELPER))])),
                (
                    "calls.plist",
                    dict([
                        ("Label", s(CALLSERVICESD)),
                        ("RunAtLoad", b(true)),
                        ("KeepAlive", b(true)),
                        ("LaunchEvents", dict([])),
                        ("MachServices", dict([("com.apple.callkit.service", b(true))])),
                    ]),
                ),
                ("unrelated.plist", dict([("Label", s("com.apple.voicemail.vmd"))])),
            ]),
        )]);
        write_plist(xpc.join("launchd.plist.orig"), &stock).unwrap();
        let cache = xpc.join("launchd.plist");
        write_plist(&cache, &dict([("LaunchDaemons", dict([]))])).unwrap();

        sync_ikernel_daemons(root, false).unwrap();
        assert!(!parse_launchd_doc(&fs::read(&cache).unwrap()).unwrap()["LaunchDaemons"]
            .as_dictionary()
            .unwrap()
            .contains_key("calls.plist"));
        for native_cellular in [false, true, true, false] {
            sync_ikernel_daemons(root, native_cellular).unwrap();
            let disabled = unmarshal(&fs::read(&path).unwrap()).unwrap().into_dictionary().unwrap();
            for label in CELLULAR_DISABLED_LABELS {
                assert_eq!(disabled.get(*label), (!native_cellular).then_some(&Value::Boolean(true)));
            }
            assert_eq!(disabled.get("com.example.user-disabled"), Some(&b(true)));
            assert_eq!(disabled.get("com.apple.voicemail.vmd"), Some(&b(true)));
        }
        let cache = parse_launchd_doc(&fs::read(&cache).unwrap()).unwrap();
        let jobs = cache["LaunchDaemons"].as_dictionary().unwrap();
        assert_eq!(jobs.len(), 4);
        assert_eq!(
            jobs["calls.plist"],
            dict([("Label", s(CALLSERVICESD)), ("MachServices", dict([("com.apple.callkit.service", b(true))]))])
        );
        assert_eq!(
            jobs["cellular.plist"],
            stock.as_dictionary().unwrap()["LaunchDaemons"].as_dictionary().unwrap()["cellular.plist"]
        );
        assert!(jobs.contains_key("noncellular.plist"));
        assert!(jobs.contains_key("helper.plist"));
    }

    #[test]
    fn test_ensure_own_jobs() {
        let dir = TempDir::new();
        let root = dir.path();
        let xpc = root.join("System/Library/xpc");
        fs::create_dir_all(&xpc).unwrap();
        let cache = xpc.join("launchd.plist");
        let firmware = dict([("Label", s("com.apple.lsd")), ("Program", s("/usr/libexec/lsd"))]);
        write_plist(
            &cache,
            &dict([("LaunchDaemons", dict([("/System/Library/LaunchDaemons/com.apple.lsd.plist", firmware.clone())]))]),
        )
        .unwrap();

        ensure_own_jobs(root).unwrap();
        let doc = unmarshal(&fs::read(&cache).unwrap()).unwrap();
        let lds = doc.as_dictionary().unwrap().get("LaunchDaemons").and_then(Value::as_dictionary).unwrap();
        assert_eq!(lds.get(INSTALLER_JOB_KEY), Some(&installer_job()));
        assert_eq!(lds.get("/System/Library/LaunchDaemons/com.apple.lsd.plist"), Some(&firmware));

        // Once there, the cache is left as it is.
        let earlier = SystemTime::now() - Duration::from_secs(3600);
        let f = fs::OpenOptions::new().write(true).open(&cache).unwrap();
        f.set_times(fs::FileTimes::new().set_accessed(earlier).set_modified(earlier)).unwrap();
        drop(f);
        let before = fs::metadata(&cache).unwrap().modified().unwrap();
        ensure_own_jobs(root).unwrap();
        let after = fs::metadata(&cache).unwrap().modified().unwrap();
        assert_eq!(after, before, "the cache was written again");
    }

    #[test]
    fn test_ensure_own_jobs_no_cache() {
        let dir = TempDir::new();
        ensure_own_jobs(dir.path()).unwrap();
    }

    #[test]
    fn dns_job_follows_installed_helper_on_fresh_migrated_and_rolled_back_roots() {
        let dir = TempDir::new();
        let root = dir.path();
        let cache = root.join("System/Library/xpc/launchd.plist");
        let daemon = root.join("usr/libexec/idroid-dns");
        fs::create_dir_all(cache.parent().unwrap()).unwrap();
        fs::create_dir_all(daemon.parent().unwrap()).unwrap();
        const SERVICE: &str = "com.apple.dnssd.service";
        const CONTROL: &str = "com.apple.mDNSResponder.control";
        let mdns = dict([
            ("Label", s("com.apple.mDNSResponder.reloaded")),
            ("MachServices", dict([(SERVICE, b(true)), (CONTROL, b(true))])),
            ("Sockets", dict([("Listeners", dict([("SockPathName", s("/var/run/mDNSResponder"))]))])),
            ("KeepAlive", b(true)),
        ]);
        let stock = dict([("LaunchDaemons", dict([(MDNS_JOB_KEY, mdns.clone())]))]);
        write_plist(&cache, &stock).unwrap();
        let udp = format!("binary\0{DNS_UDP_MARKER}\0more");
        write_file(&daemon, udp.as_bytes(), 0o755).unwrap();
        prune_launchd_cache(root).unwrap();
        let check = |installed: bool, legacy: bool| {
            assert_eq!(validate_native_dns(&cache).is_ok(), installed && !legacy);
            let doc = parse_launchd_doc(&fs::read(&cache).unwrap()).unwrap();
            let jobs = doc["LaunchDaemons"].as_dictionary().unwrap();
            let responder = jobs[MDNS_JOB_KEY].as_dictionary().unwrap();
            let services = responder["MachServices"].as_dictionary().unwrap();
            assert_eq!(services.get(CONTROL), Some(&b(true)));
            assert_eq!(services.get(SERVICE), (!legacy).then(|| b(true)).as_ref());
            if !legacy {
                assert_eq!(jobs[MDNS_JOB_KEY], mdns);
            }
            let job = jobs.get(DNS_JOB_KEY).and_then(Value::as_dictionary);
            assert_eq!(job.is_some(), installed);
            if let Some(job) = job {
                assert_eq!(job.get("MachServices"), legacy.then(|| dict([(SERVICE, b(true))])).as_ref());
                assert_eq!(job["UserName"], s("mobile"));
                assert_eq!(job["RunAtLoad"], b(true));
                assert_eq!(job["KeepAlive"], b(true));
            }
            let mut unchanged = jobs.clone();
            assert!(!own_jobs(root, &mut unchanged));
        };
        check(true, false);
        // Older sync-v54 used an empty file for any installed helper. Simulate
        // that layout, then refresh in place even without a launchd.plist.orig.
        fs::remove_file(cache.with_extension("plist.orig")).unwrap();
        for legacy in [true, false, true] {
            write_file(&daemon, if legacy { b"" } else { udp.as_bytes() }, 0o755).unwrap();
            ensure_own_jobs(root).unwrap();
            check(true, legacy);
        }
        fs::remove_file(&daemon).unwrap();
        ensure_own_jobs(root).unwrap();
        check(false, false);
    }

    #[test]
    fn test_prune_keeps_own_jobs() {
        let dir = TempDir::new();
        let root = dir.path();
        let xpc = root.join("System/Library/xpc");
        fs::create_dir_all(&xpc).unwrap();
        let cache = xpc.join("launchd.plist");
        write_plist(&cache, &dict([("LaunchDaemons", dict([]))])).unwrap();
        prune_launchd_cache(root).unwrap();
        let doc = unmarshal(&fs::read(&cache).unwrap()).unwrap();
        let jobs = doc.as_dictionary().unwrap().get("LaunchDaemons").and_then(Value::as_dictionary).unwrap();
        assert!(jobs.contains_key(INSTALLER_JOB_KEY));
    }

    #[test]
    fn test_job_reprune_old_root() {
        for stamp in ["p1-2-v3\n", "p1-2-v7\n", "p1-2-v10\n", "p1-2-v11\n", ""] {
            reprune_old_root(stamp);
        }
    }

    fn reprune_old_root(stamp: &str) {
        let dir = TempDir::new();
        let root = dir.path();
        let xpc = root.join("System/Library/xpc");
        let db = root.join("private/var/db/com.apple.xpc.launchd");
        fs::create_dir_all(&xpc).unwrap();
        fs::create_dir_all(&db).unwrap();
        const CHRONOD_KEY: &str = "/System/Library/LaunchDaemons/com.apple.chronod.plist";
        const PHOTO_KEY: &str = "/System/Library/LaunchDaemons/com.apple.photoanalysisd.plist";
        let photo_services = dict([("com.example.photos", b(true))]);
        const POSTER: &str = "/System/Library/ExtensionKit/Extensions/CollectionsPoster.appex";
        let cache = xpc.join("launchd.plist");
        write_plist(
            xpc.join("launchd.plist.orig"),
            &dict([
                (
                    "LaunchDaemons",
                    dict([
                        (
                            CHRONOD_KEY,
                            dict([
                                ("Label", s("com.apple.chronod")),
                                ("RunAtLoad", b(true)),
                                ("MachServices", dict([("com.apple.chronoservices", b(true))])),
                            ]),
                        ),
                        (
                            PHOTO_KEY,
                            dict([
                                ("Label", s("com.apple.photoanalysisd")),
                                ("MachServices", photo_services.clone()),
                                ("RunAtLoad", b(true)),
                                ("KeepAlive", b(true)),
                                ("LaunchEvents", dict([])),
                            ]),
                        ),
                    ]),
                ),
                ("AppExtensions", dict([(POSTER, dict([]))])),
            ]),
        )
        .unwrap();
        write_plist(&cache, &dict([("LaunchDaemons", dict([])), ("AppExtensions", dict([]))])).unwrap();
        if !stamp.is_empty() {
            fs::write(xpc.join(".launchd.pruned"), stamp).unwrap();
        }
        write_plist(
            db.join("disabled.plist"),
            &dict([("com.apple.chronod", b(true)), ("com.apple.photoanalysisd", b(true))]),
        )
        .unwrap();

        job_cmd(&["-root".into(), root.to_string_lossy().into_owned()]).unwrap();
        let doc = unmarshal(&fs::read(&cache).unwrap()).unwrap();
        let doc_dict = doc.as_dictionary().unwrap();
        let jobs = doc_dict.get("LaunchDaemons").and_then(Value::as_dictionary).unwrap();
        let chronod = jobs.get(CHRONOD_KEY).and_then(Value::as_dictionary).unwrap();
        assert_eq!(chronod.get("RunAtLoad").and_then(Value::as_boolean), Some(true));
        assert!(chronod.contains_key("MachServices"));
        assert_eq!(
            jobs.get(PHOTO_KEY),
            Some(&dict([("Label", s("com.apple.photoanalysisd")), ("MachServices", photo_services)]))
        );
        assert!(jobs.contains_key(INSTALLER_JOB_KEY));
        let appex = doc_dict.get("AppExtensions").and_then(Value::as_dictionary).unwrap();
        assert!(appex.contains_key(POSTER));
        let disabled = unmarshal(&fs::read(db.join("disabled.plist")).unwrap()).unwrap();
        let disabled_dict = disabled.as_dictionary().unwrap();
        assert!(!disabled_dict.contains_key("com.apple.chronod"));
        assert!(!disabled_dict.contains_key("com.apple.photoanalysisd"));
        assert_eq!(fs::read(xpc.join(".launchd.pruned")).unwrap(), LAUNCHD_PRUNE_VERSION);
    }

    #[test]
    fn test_disable_daemons_preserves_existing_on_failure() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = TempDir::new();
        let db = dir.join("com.apple.xpc.launchd");
        fs::create_dir_all(&db).unwrap();
        let path = db.join("disabled.plist");
        write_plist(&path, &dict([("com.apple.chronod", b(true)), ("com.example.kept", b(true))])).unwrap();
        let before = fs::read(&path).unwrap();
        fs::set_permissions(&db, fs::Permissions::from_mode(0o555)).unwrap();
        struct Restore<'a>(&'a Path);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o755));
            }
        }
        let _restore = Restore(&db);

        assert!(disable_daemons(&db, false).is_err(), "expected error writing into read-only directory");
        let after = fs::read(&path).unwrap();
        assert_eq!(after, before);
        assert!(fs::metadata(db.join("disabled.migrated")).is_err_and(|e| e.kind() == ErrorKind::NotFound));
    }

    #[test]
    fn test_locationd_is_the_phones_alone() {
        for watch in [false, true] {
            let dir = TempDir::new();
            let db = dir.join("com.apple.xpc.launchd");
            disable_daemons(&db, watch).unwrap();
            let disabled = unmarshal(&fs::read(db.join("disabled.plist")).unwrap()).unwrap();
            let off = disabled.as_dictionary().unwrap().contains_key("com.apple.locationd");
            assert_eq!(off, watch, "watch={watch}: locationd disabled={off}");
        }
    }

    #[test]
    fn test_sharingd_serves_the_share_sheet() {
        assert!(!LAUNCHD_DISABLED_LABELS.contains(&"com.apple.sharingd"));
        let dir = TempDir::new();
        let db = dir.join("com.apple.xpc.launchd");
        fs::create_dir_all(&db).unwrap();
        let old = marshal_xml_indent(&dict([("com.apple.sharingd", b(true))])).unwrap();
        fs::write(db.join("disabled.plist"), old).unwrap();
        disable_daemons(&db, false).unwrap();
        let disabled = unmarshal(&fs::read(db.join("disabled.plist")).unwrap()).unwrap();
        assert!(!disabled.as_dictionary().unwrap().contains_key("com.apple.sharingd"));
    }

    // siriactionsd and linkd are not disabled: a Control widget's action is made a
    // CHSIntentReference through them, and an old root that has them disabled gets them back.
    #[test]
    fn test_control_widget_intent_daemons() {
        let labels = ["com.apple.siriactionsd", "com.apple.linkd"];
        for want in labels {
            assert!(!LAUNCHD_DISABLED_LABELS.contains(&want), "{want} is in LAUNCHD_DISABLED_LABELS");
        }
        let dir = TempDir::new();
        let db = dir.join("com.apple.xpc.launchd");
        fs::create_dir_all(&db).unwrap();
        let old = marshal_xml_indent(&dict([(labels[0], b(true)), (labels[1], b(true))])).unwrap();
        fs::write(db.join("disabled.plist"), old).unwrap();
        disable_daemons(&db, false).unwrap();
        let disabled = unmarshal(&fs::read(db.join("disabled.plist")).unwrap()).unwrap();
        let map = disabled.as_dictionary().unwrap();
        for l in labels {
            assert!(!map.contains_key(l), "{l} still disabled on a root that had it so");
        }
    }

    #[test]
    fn test_prepare_macos_data_umask_and_launch_agents() {
        use crate::macos::{ensure_mac_framebuffer_prefs, prepare_macos_data, repair_macos_data};
        use crate::plistx::write_xml_plist;
        use crate::util::{mkdir_all, UmaskGuard};

        let _umask_lock = crate::util::testutil::lock_umask();
        let dir = TempDir::new();
        let root = dir.path();

        // Seed the stock template modes even when the host runs the suite with
        // umask 0077. The restrictive mask belongs to preparation below.
        let _template_mask = UmaskGuard::set(0o022);
        for d in [
            "System/Library/Templates/Data/private/etc",
            "System/Library/Templates/Data/private/var/db",
            "System/Library/xpc",
            "System/Library/LaunchDaemons",
            "System/Library/LaunchAgents",
            "usr/bin",
            "usr/libexec",
        ] {
            mkdir_all(root.join(d), 0o755).unwrap();
        }
        write_file(root.join("usr/bin/ruby"), b"x", 0o755).unwrap();
        write_file(root.join("usr/libexec/stub"), b"x", 0o755).unwrap();

        let agent_spec = |label: &str| {
            dict([
                ("Label", s(label)),
                ("Program", s("/usr/libexec/stub")),
                ("RunAtLoad", b(true)),
                ("KeepAlive", b(true)),
                ("LaunchEvents", dict([("x", b(true))])),
            ])
        };
        write_plist(
            root.join("System/Library/xpc/launchd.plist"),
            &dict([(
                "LaunchDaemons",
                dict([
                    ("/System/Library/LaunchAgents/com.apple.Finder.plist", agent_spec("com.apple.Finder")),
                    ("/System/Library/LaunchAgents/com.apple.Siri.plist", agent_spec("com.apple.Siri.agent")),
                    ("/System/Library/LaunchAgents/com.apple.someother.plist", agent_spec("com.apple.someother")),
                ]),
            )]),
        )
        .unwrap();
        for (name, label) in [
            ("com.apple.Finder.plist", "com.apple.Finder"),
            ("com.apple.Siri.plist", "com.apple.Siri.agent"),
            ("com.apple.someother.plist", "com.apple.someother"),
        ] {
            write_xml_plist(root.join("System/Library/LaunchAgents").join(name), &agent_spec(label)).unwrap();
        }

        // Simulate Android Zygote's umask 0077.
        let _guard = UmaskGuard::set(0o077);

        prepare_macos_data(root).unwrap();

        // Verify /.resolve/33 -> .. symlink and non-0700/0600 permissions.
        assert_eq!(fs::read_link(root.join(".resolve/33")).unwrap(), Path::new(".."));
        for (rel, want) in [
            ("private/etc", 0o755),
            ("private/var", 0o755),
            ("private/var/db", 0o755),
            ("private/var/db/.AppleSetupDone", 0o644),
            ("Library/Preferences/com.apple.windowserver.plist", 0o644),
            ("Library/Application Support/iDroid/desktop-init.rb", 0o755),
            ("private/var/db/dslocal/nodes/Default/users/darwin.plist", 0o600),
        ] {
            let perm = fs::metadata(root.join(rel)).unwrap().permissions().mode() & 0o777;
            assert_eq!(perm, want, "{rel} mode = {perm:#o}, want {want:#o}");
        }

        // Verify 8-bit framebuffer prefs.
        let ws_val =
            unmarshal(&fs::read(root.join("Library/Preferences/com.apple.windowserver.plist")).unwrap()).unwrap();
        let ws = ws_val.as_dictionary().unwrap();
        assert_eq!(ws.get("CAEnableDeepFramebuffer").and_then(Value::as_boolean), Some(false));
        assert_eq!(ws.get("CADeviceUseCIF10").and_then(Value::as_boolean), Some(false));
        assert_eq!(ws.get("CAUseSWCursor").and_then(Value::as_boolean), Some(true));

        // Verify LaunchAgents pruning: Finder kept with RunAtLoad, Siri removed, someother stripped to on-demand.
        assert!(!root.join("System/Library/LaunchAgents/com.apple.Siri.plist").exists());
        let read_agent = |name: &str| {
            unmarshal(&fs::read(root.join("System/Library/LaunchAgents").join(name)).unwrap())
                .unwrap()
                .into_dictionary()
                .unwrap()
        };
        let finder = read_agent("com.apple.Finder.plist");
        assert_eq!(finder.get("RunAtLoad").and_then(Value::as_boolean), Some(true));
        let other = read_agent("com.apple.someother.plist");
        assert!(!other.contains_key("RunAtLoad"));
        assert!(!other.contains_key("KeepAlive"));
        assert!(!other.contains_key("LaunchEvents"));
        let desktop = read_agent("dev.idroid.macos.desktop.plist");
        assert!(desktop.contains_key("KeepAlive"));
        assert!(!root.join("Library/LaunchAgents/dev.idroid.macos.desktop.plist").exists());

        let cache_doc = unmarshal(&fs::read(root.join("System/Library/xpc/launchd.plist")).unwrap()).unwrap();
        let lds = cache_doc.as_dictionary().unwrap().get("LaunchDaemons").and_then(Value::as_dictionary).unwrap();
        assert!(lds.contains_key("/System/Library/LaunchAgents/dev.idroid.macos.desktop.plist"));
        assert!(!lds.contains_key("/System/Library/LaunchAgents/com.apple.Siri.plist"));
        let cached_finder =
            lds.get("/System/Library/LaunchAgents/com.apple.Finder.plist").and_then(Value::as_dictionary).unwrap();
        assert_eq!(cached_finder.get("RunAtLoad").and_then(Value::as_boolean), Some(true));
        let cached_other =
            lds.get("/System/Library/LaunchAgents/com.apple.someother.plist").and_then(Value::as_dictionary).unwrap();
        assert!(!cached_other.contains_key("RunAtLoad"));
        assert!(!cached_other.contains_key("KeepAlive"));

        // Verify repair_macos_data preserves unrelated user/system preferences while updating FB keys.
        let gp_path = root.join("Library/Preferences/.GlobalPreferences.plist");
        write_plist(&gp_path, &dict([("AppleInterfaceStyle", s("Dark")), ("CAEnableDeepFramebuffer", b(true))]))
            .unwrap();
        repair_macos_data(root).unwrap();
        let gp_val = unmarshal(&fs::read(&gp_path).unwrap()).unwrap();
        let gp = gp_val.as_dictionary().unwrap();
        assert_eq!(gp.get("AppleInterfaceStyle").and_then(Value::as_string), Some("Dark"));
        assert_eq!(gp.get("CAEnableDeepFramebuffer").and_then(Value::as_boolean), Some(false));
        assert_eq!(gp.get("CADeviceUseCIF10").and_then(Value::as_boolean), Some(false));
        assert_eq!(gp.get("CAUseSWCursor").and_then(Value::as_boolean), Some(true));

        // Verify undecodable existing preference files return an error and are not clobbered.
        let corrupt = b"not a valid plist";
        write_file(&gp_path, corrupt, 0o644).unwrap();
        assert!(
            ensure_mac_framebuffer_prefs(root).is_err(),
            "ensure_mac_framebuffer_prefs succeeded on undecodable plist"
        );
        assert_eq!(fs::read(&gp_path).unwrap(), corrupt);
    }

    // Verifies that `fwprep job` re-prunes an older macOS root from its .orig backup under
    // Android's umask 0077, strips newly disabled daemons/agents (including daemon-side
    // PowerUIAgent, airportd, replayd, and axassetsd), preserves the desktop backdrop agent,
    // stamps .launchd.pruned, and skips subsequent runs once current.
    #[test]
    fn test_refresh_mac_launchd_prunes_once() {
        use crate::macos::MAC_LAUNCHD_PRUNE_VERSION;
        use crate::plistx::marshal_xml;
        use crate::util::{chmod, mkdir_all, UmaskGuard};

        let _umask_lock = crate::util::testutil::lock_umask();
        let dir = TempDir::new();
        let root = dir.path();
        for rel in [
            "System/Library/CoreServices",
            "System/Library/xpc",
            "System/Library/LaunchDaemons",
            "System/Library/LaunchAgents",
            "Library/Application Support/iDroid",
        ] {
            mkdir_all(root.join(rel), 0o755).unwrap();
        }
        let sys_ver = marshal_xml(&dict([("ProductName", s("macOS"))])).unwrap();
        write_file(root.join("System/Library/CoreServices/SystemVersion.plist"), &sys_ver, 0o644).unwrap();
        write_file(root.join("Library/Application Support/iDroid/desktop-init.rb"), b"#!/usr/bin/ruby\n", 0o755)
            .unwrap();

        let orig_cache = dict([(
            "LaunchDaemons",
            dict([
                (
                    "/System/Library/LaunchDaemons/com.apple.WindowServer.plist",
                    dict([("Label", s("com.apple.WindowServer")), ("RunAtLoad", b(true))]),
                ),
                (
                    "/System/Library/LaunchDaemons/com.apple.airportd.plist",
                    dict([
                        ("Label", s("com.apple.airportd")),
                        ("MachServices", dict([("com.apple.airportd", b(true))])),
                    ]),
                ),
                (
                    "/System/Library/LaunchDaemons/com.apple.PowerUIAgent.plist",
                    dict([
                        ("Label", s("com.apple.PowerUIAgent")),
                        ("MachServices", dict([("com.apple.PowerUIAgent", b(true))])),
                    ]),
                ),
                (
                    "/System/Library/LaunchAgents/com.apple.Finder.plist",
                    dict([("Label", s("com.apple.Finder")), ("RunAtLoad", b(true))]),
                ),
                (
                    "/System/Library/LaunchAgents/com.apple.replayd.plist",
                    dict([("Label", s("com.apple.replayd")), ("MachServices", dict([("com.apple.replayd", b(true))]))]),
                ),
                (
                    "/System/Library/LaunchAgents/com.apple.accessibility.axassetsd.plist",
                    dict([
                        ("Label", s("com.apple.accessibility.axassetsd")),
                        ("MachServices", dict([("com.apple.axassetsd", b(true))])),
                    ]),
                ),
            ]),
        )]);
        let cache_path = root.join("System/Library/xpc/launchd.plist");
        write_plist(&cache_path, &orig_cache).unwrap();
        for (name, job) in [
            ("com.apple.Finder.plist", dict([("Label", s("com.apple.Finder")), ("RunAtLoad", b(true))])),
            ("com.apple.replayd.plist", dict([("Label", s("com.apple.replayd"))])),
            ("com.apple.accessibility.axassetsd.plist", dict([("Label", s("com.apple.accessibility.axassetsd"))])),
        ] {
            let b = marshal_xml(&job).unwrap();
            write_file(root.join("System/Library/LaunchAgents").join(name), &b, 0o644).unwrap();
        }

        {
            let _guard = UmaskGuard::set(0o077);
            job_cmd(&["-root".into(), root.to_string_lossy().into_owned()]).unwrap();
        }

        let stamp_path = root.join("System/Library/xpc/.launchd.pruned");
        assert_eq!(fs::read(&stamp_path).unwrap(), MAC_LAUNCHD_PRUNE_VERSION.as_bytes());
        for rel in ["System/Library/LaunchDaemons", "System/Library/LaunchAgents"] {
            let perm = fs::metadata(root.join(rel)).unwrap().permissions().mode() & 0o777;
            assert_eq!(perm, 0o755, "{rel} mode = {perm:#o}, want 0755");
        }

        let doc = unmarshal(&fs::read(&cache_path).unwrap()).unwrap();
        let lds = doc.as_dictionary().unwrap().get("LaunchDaemons").and_then(Value::as_dictionary).unwrap();
        for removed in [
            "/System/Library/LaunchDaemons/com.apple.airportd.plist",
            "/System/Library/LaunchDaemons/com.apple.PowerUIAgent.plist",
            "/System/Library/LaunchAgents/com.apple.replayd.plist",
            "/System/Library/LaunchAgents/com.apple.accessibility.axassetsd.plist",
        ] {
            assert!(!lds.contains_key(removed), "expected {removed} pruned from launchd.plist");
        }
        assert!(lds.contains_key("/System/Library/LaunchDaemons/com.apple.WindowServer.plist"));
        assert!(lds.contains_key("/System/Library/LaunchAgents/com.apple.Finder.plist"));
        assert!(root.join("System/Library/LaunchAgents/dev.idroid.macos.desktop.plist").exists());
        assert!(!root.join("System/Library/LaunchAgents/com.apple.replayd.plist").exists());

        // Second run with matching stamp must be a no-op (overwrite launchd.plist with sentinel and ensure untouched).
        let sentinel = b"sentinel-keep";
        chmod(&cache_path, 0o644).unwrap();
        write_file(&cache_path, sentinel, 0o644).unwrap();
        job_cmd(&["-root".into(), root.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(fs::read(&cache_path).unwrap(), sentinel);
    }
}
