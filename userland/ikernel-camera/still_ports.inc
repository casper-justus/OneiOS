// SPDX-License-Identifier: GPL-3.0-or-later
// The ISP advertises all physical ports for preview and lens switching. The
// 24B156 still coordinator has inputs only for the primary stream, an optional
// Bravo tele stream and an optional infrared stream. Its non-ZSL path connects
// every source dictionary entry even when inputForPortType: returned nil.
// Restrict just that sink's copy to the capture device's actual input set.
enum { STILL_WIDE = 1, STILL_ULTRA = 2, STILL_TELE = 4 };

static unsigned oneios_still_port_mask(unsigned sources, unsigned primary, unsigned tele) {
  const unsigned rear = STILL_WIDE | STILL_ULTRA | STILL_TELE;
  if ((sources & ~rear) || !(sources & primary) || (primary & (primary - 1)) ||
      (tele && tele != STILL_TELE)) return sources;
  return sources & (primary | tele);
}

static unsigned oneios_still_port(id name) {
  if ([@"PortTypeBack" isEqual:name]) return STILL_WIDE;
  if ([@"PortTypeBackSuperWide" isEqual:name]) return STILL_ULTRA;
  if ([@"PortTypeBackTelephoto" isEqual:name]) return STILL_TELE;
  return 0;
}

static id oneios_still_get(id object, const char *name) {
  SEL getter = sel_registerName(name);
  return [object respondsToSelector:getter] ? ((id (*)(id, SEL))objc_msgSend)(object, getter) : nil;
}

static NSDictionary *oneios_still_sources(id device, NSDictionary *sources) {
  if (![sources isKindOfClass:[NSDictionary class]] || sources.count < 2 || sources.count > 3 ||
      ![device isKindOfClass:objc_getClass("BWFigVideoCaptureDevice")]) return sources;
  unsigned available = 0;
  for (id key in sources) {
    unsigned port = oneios_still_port(key);
    // Leave mixed graphs, including Pearl, and future port types alone.
    if (!port) return sources;
    available |= port;
  }
  id primary = oneios_still_get(device, "captureStream");
  id bravo = oneios_still_get(device, "bravoTelephotoCaptureStream");
  unsigned base = oneios_still_port(oneios_still_get(primary, "portType"));
  unsigned tele = oneios_still_port(oneios_still_get(bravo, "portType"));
  if (bravo && !tele) return sources;
  unsigned keep = oneios_still_port_mask(available, base, tele);
  if (keep == available) return sources;
  NSMutableDictionary *selected = [NSMutableDictionary dictionaryWithCapacity:sources.count];
  for (NSString *key in sources)
    if (keep & oneios_still_port(key)) selected[key] = sources[key];
  fprintf(stderr, "camera-provider still ports %#x -> %#x (primary %#x)\n", available, keep, base);
  return selected;
}

typedef id (*oneios_sink_init_fn)(id, SEL, id, id, id, id, id, id, id);
static oneios_sink_init_fn oneios_original_sink_init;
static id oneios_init_still_sink(id self, SEL cmd, id config, id device, id outputs,
                                  id delegate, id scheduler, id graph, id name) {
  return oneios_original_sink_init(self, cmd, config, device, oneios_still_sources(device, outputs),
                                    delegate, scheduler, graph, name);
}

static void oneios_install_still_sink(void) {
  Class sink = objc_getClass("FigCaptureStillImageSinkPipeline");
  if (!sink) return;
  @synchronized ((id)sink) {
    if (oneios_original_sink_init) return;
    SEL init = sel_registerName("initWithConfiguration:captureDevice:sourceOutputsByPortType:"
                                "captureStatusDelegate:inferenceScheduler:graph:name:");
    Method m = class_getInstanceMethod(sink, init);
    if (!m || method_getNumberOfArguments(m) != 9) return;
    char type[8];
    method_getReturnType(m, type, sizeof(type));
    if (type[0] != '@') return;
    for (unsigned i = 2; i < 9; ++i) {
      method_getArgumentType(m, i, type, sizeof(type));
      if (type[0] != '@') return;
    }
    oneios_original_sink_init = (oneios_sink_init_fn)method_getImplementation(m);
    if (oneios_original_sink_init)
      method_setImplementation(m, (IMP)oneios_init_still_sink);
  }
}
