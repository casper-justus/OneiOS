// SPDX-License-Identifier: MIT
// Included after the pinned UDP helper's interface and PF_ROUTE reader.
// wifid resolves State:/Network/Service/<id>/IPv4 via the matching Setup
// Interface. The fallback service has no such record, even when IPMonitor
// elects it primary. Keep setup, user DNS and non-bridge state read-only.

#define SETUP_PREFIX "Setup:/Network/Service/"
#define STATE_PREFIX "State:/Network/Service/"
#define FALLBACK_ID "dev.idroid.en0"
#define OWNER CFSTR("OneiOSHostLease")
#define SETUP_PATTERN "^" SETUP_PREFIX "[^/]+/(Interface|IPv4|DNS)$"
#define STATE_PATTERN "^" STATE_PREFIX "([[:xdigit:]]{8}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{12}|dev[.]idroid[.]en0)/(IPv4|DNS)$"

static CFTypeRef property(CFTypeRef dict, CFStringRef key) {
  return dict && CFGetTypeID(dict) == CFDictionaryGetTypeID() ? CFDictionaryGetValue(dict, key) : NULL;
}

static CFStringRef service_key(CFStringRef domain, CFStringRef service, CFStringRef entity) {
  return CFStringCreateWithFormat(NULL, NULL, CFSTR("%@%@/%@"), domain, service, entity);
}

struct En0Setup {
  CFStringRef interface;
  int ambiguous;
};

static void find_en0(const void* key, const void* value, void* context) {
  if (!CFStringHasPrefix(key, CFSTR(SETUP_PREFIX)) || !CFStringHasSuffix(key, CFSTR("/Interface"))) return;
  CFTypeRef name = property(value, CFSTR("DeviceName"));
  if (!name || !CFEqual(name, CFSTR("en0"))) return;
  struct En0Setup* setup = context;
  if (setup->interface) setup->ambiguous = 1;
  setup->interface = key;
}

// The caller owns the returned service ID. A manual or ambiguous en0
// configuration belongs to iOS. Do not create a competing primary service.
static CFStringRef host_service(CFDictionaryRef snapshot, const struct Lease* lease, int* dns) {
  *dns = 1;
  if (!lease) return NULL;
  struct En0Setup setup = {0};
  if (!lease->cellular) CFDictionaryApplyFunction(snapshot, find_en0, &setup);
  if (!setup.interface) return CFRetain(CFSTR(FALLBACK_ID));
  if (setup.ambiguous) return NULL;

  const CFIndex start = sizeof(SETUP_PREFIX) - 1;
  CFIndex length = CFStringGetLength(setup.interface) - start - (sizeof("/Interface") - 1);
  if (length != 36) return NULL;
  CFStringRef id = CFStringCreateWithSubstring(NULL, setup.interface, CFRangeMake(start, length));
  char text[37];
  if (!CFStringGetCString(id, text, sizeof text, kCFStringEncodingASCII)) goto invalid;
  for (int i = 0; i < 36; ++i) {
    if (i == 8 || i == 13 || i == 18 || i == 23) {
      if (text[i] != '-') goto invalid;
    } else if (!text[i] || !strchr("0123456789abcdefABCDEF", text[i])) goto invalid;
  }
  CFStringRef ip_key = service_key(CFSTR(SETUP_PREFIX), id, CFSTR("IPv4"));
  CFTypeRef method = property(CFDictionaryGetValue(snapshot, ip_key), CFSTR("ConfigMethod"));
  CFRelease(ip_key);
  if (!method || !CFEqual(method, CFSTR("DHCP"))) goto invalid;
  CFStringRef dns_key = service_key(CFSTR(SETUP_PREFIX), id, CFSTR("DNS"));
  CFTypeRef manual = property(CFDictionaryGetValue(snapshot, dns_key), CFSTR("ServerAddresses"));
  if (manual && (CFGetTypeID(manual) != CFArrayGetTypeID() || CFArrayGetCount(manual))) *dns = 0;
  CFRelease(dns_key);
  return id;
invalid:
  CFRelease(id);
  return NULL;
}

static int bridge_value(CFStringRef key, CFTypeRef value) {
  // Pre-upgrade versions owned the two exact fallback keys without a marker.
  return CFEqual(key, CFSTR(SERVICE_KEY "IPv4")) || CFEqual(key, CFSTR(SERVICE_KEY "DNS")) ||
         property(value, OWNER) == kCFBooleanTrue;
}

struct LeaseChanges {
  CFMutableDictionaryRef set;
  CFMutableArrayRef remove;
};

// Called only on entries in SETUP_PATTERN or STATE_PATTERN. Remove stale
// bridge values even after a helper restart. Never remove a replacement.
static void reconcile(const void* key, const void* value, void* context) {
  struct LeaseChanges* changes = context;
  if (!CFStringHasPrefix(key, CFSTR(STATE_PREFIX))) return;
  CFTypeRef desired = CFDictionaryGetValue(changes->set, key);
  if (desired) {
    if (!bridge_value(key, value) || CFEqual(desired, value)) CFDictionaryRemoveValue(changes->set, key);
  } else if (bridge_value(key, value)) {
    CFArrayAppendValue(changes->remove, key);
  }
}

static void plan_lease(CFDictionaryRef snapshot, const struct Lease* lease, struct LeaseChanges* changes) {
  int dns;
  CFStringRef id = host_service(snapshot, lease, &dns);
  if (id) {
    CFStringRef ip_key = service_key(CFSTR(STATE_PREFIX), id, CFSTR("IPv4"));
    CFStringRef dns_key = service_key(CFSTR(STATE_PREFIX), id, CFSTR("DNS"));
    CFTypeRef ip = CFDictionaryGetValue(snapshot, ip_key);
    if (!ip || bridge_value(ip_key, ip)) {
      CFArrayRef addresses = one_address(lease->addr), masks = one_address(lease->mask);
      CFArrayRef router = one_address(lease->router);
      const void* ip_keys[] = {OWNER, CFSTR("Addresses"), CFSTR("SubnetMasks"), CFSTR("InterfaceName"), CFSTR("Router")};
      const void* ip_values[] = {kCFBooleanTrue, addresses, masks,
          lease->cellular ? CFSTR("pdp_ip0") : CFSTR("en0"), CFArrayGetValueAtIndex(router, 0)};
      CFDictionaryRef ipv4 = dictionary(ip_keys, ip_values, lease->router.s_addr ? 5 : 4);
      CFDictionarySetValue(changes->set, ip_key, ipv4);
      CFRelease(router);
      CFRelease(masks);
      CFRelease(addresses);
      if (dns) {
        CFArrayRef servers = one_address((struct in_addr){htonl(INADDR_LOOPBACK)});
        const void* root = CFSTR("");
        CFArrayRef domains = CFArrayCreate(NULL, &root, 1, &kCFTypeArrayCallBacks);
        const void* keys[] = {OWNER, CFSTR("ServerAddresses"), CFSTR("SupplementalMatchDomains")};
        const void* values[] = {kCFBooleanTrue, servers, domains};
        CFDictionaryRef resolver = dictionary(keys, values, lease->router.s_addr ? 2 : 3);
        CFDictionarySetValue(changes->set, dns_key, resolver);
        // configd's separate DHCP client clears the configured service on
        // 'no server' even while the host lease is valid. wifid needs that
        // UUID, but IPMonitor can still use our private service during the
        // gap before refresh. Share the exact same routed lease and resolver.
        // Never offer an alternate path around a foreign DNS publisher.
        CFTypeRef existing = CFDictionaryGetValue(snapshot, dns_key);
        if (lease->router.s_addr && !CFEqual(id, CFSTR(FALLBACK_ID)) &&
            (!existing || bridge_value(dns_key, existing))) {
          CFDictionarySetValue(changes->set, CFSTR(SERVICE_KEY "IPv4"), ipv4);
          CFDictionarySetValue(changes->set, CFSTR(SERVICE_KEY "DNS"), resolver);
        }
        CFRelease(resolver);
        CFRelease(domains);
        CFRelease(servers);
      }
      CFRelease(ipv4);
    }
    CFRelease(dns_key);
    CFRelease(ip_key);
    CFRelease(id);
  }
  CFDictionaryApplyFunction(snapshot, reconcile, changes);
}

#ifndef ONEIOS_LEASE_TEST
extern CFDictionaryRef store_snapshot(SCDynamicStoreRef, CFArrayRef, CFArrayRef)
    __asm__("_SCDynamicStoreCopyMultiple");
extern Boolean store_watch(SCDynamicStoreRef, CFArrayRef, CFArrayRef)
    __asm__("_SCDynamicStoreSetNotificationKeys");
extern Boolean store_schedule(SCDynamicStoreRef, dispatch_queue_t)
    __asm__("_SCDynamicStoreSetDispatchQueue");

// A single serial queue owns the session, changes and recovery timer.
static SCDynamicStoreRef current_store;
static void refresh(SCDynamicStoreRef store, CFArrayRef keys, void* context) {
  if (store != current_store) return;
  struct Lease now;
  int up = read_lease(&now);
  if (up < 0) return;  // No snapshot. Preserve the last working lease.
  const void* patterns[] = {CFSTR(SETUP_PATTERN), CFSTR(STATE_PATTERN)};
  CFArrayRef query = CFArrayCreate(NULL, patterns, 2, &kCFTypeArrayCallBacks);
  CFDictionaryRef snapshot = store_snapshot(store, NULL, query);
  CFRelease(query);
  if (snapshot) {
    struct LeaseChanges changes = {
      CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks),
      CFArrayCreateMutable(NULL, 0, &kCFTypeArrayCallBacks)
    };
    plan_lease(snapshot, up ? &now : NULL, &changes);
    CFRelease(snapshot);
    int dirty = CFDictionaryGetCount(changes.set) || CFArrayGetCount(changes.remove);
    int done = !dirty || store_set(store, changes.set, changes.remove, NULL);
    CFRelease(changes.remove);
    CFRelease(changes.set);
    if (done) return;
  }
  fprintf(stderr, "idroid-dns: lease store unavailable: %s\n", sc_error_string(sc_error()));
  current_store = NULL;
  store_schedule(store, NULL);
  CFRelease(store);
}

static void publish_service(void) {
  dispatch_queue_t queue = dispatch_queue_create("dev.idroid.dns.service", NULL);
  dispatch_source_t timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, queue);
  dispatch_source_set_event_handler(timer, ^{
    if (!current_store) {
      current_store = store_create(NULL, CFSTR("dev.idroid.dns"), refresh, NULL);
      if (!current_store) return;
      // Do not subscribe to our own service writes. Keep the existing recovery
      // interval for lost notifications, configd restarts and route-only changes.
      const void* keys[] = {CFSTR("State:/Network/Interface/en0/IPv4"), CFSTR("State:/Network/Interface/en0/Link"),
          CFSTR("State:/Network/Interface/en0/IPConfigurationBusy"), CFSTR("State:/Network/Interface/pdp_ip0/IPv4")};
      const void* pattern = CFSTR(SETUP_PATTERN);
      CFArrayRef watch = CFArrayCreate(NULL, keys, 4, &kCFTypeArrayCallBacks);
      CFArrayRef setup = CFArrayCreate(NULL, &pattern, 1, &kCFTypeArrayCallBacks);
      if (store_watch(current_store, watch, setup)) store_schedule(current_store, queue);
      CFRelease(watch);
      CFRelease(setup);
    }
    refresh(current_store, NULL, NULL);
  });
  dispatch_source_set_timer(timer, DISPATCH_TIME_NOW, kRecheckSeconds * NSEC_PER_SEC, NSEC_PER_SEC);
  dispatch_resume(timer);
}
#endif
