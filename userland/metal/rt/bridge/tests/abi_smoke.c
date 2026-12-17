/* SPDX-License-Identifier: MIT */
/* The rt bridge's C ABI as the frontend calls it, compiled against NativeMetal's own headers (NativeMetalObjects.h), so the C
 * compiler lays out every struct the Rust side reads: a mismatch shows as a wrong result here, not as a crash on the phone.
 * Run on the build laptop against a real driver (userland/metal/rt/build.sh abi DRIVER: ANV). Each check prints one line; the
 * exit status is the number of checks that failed. */
#include "NativeMetalObjects.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>

static int failures;
size_t m2v_memory_census(uint64_t *out, size_t count);
bool nmb_encoder_memory_barrier(NmbEncoder *encoder);
/* setImageblockWidth:height: (the bridge's abi/command.rs; the frontend declares it weak). */
bool nmb_compute_set_imageblock_size(NmbEncoder *encoder, uint32_t width, uint32_t height);
NmbTexture *nmb_texture_new_swizzle(NmbDevice *, const struct NmbTextureDescriptor *, uint32_t swizzle);
NmbTexture *nmb_texture_new_on_buffer_swizzle(NmbBuffer *, const struct NmbTextureDescriptor *, uint64_t offset, uint64_t bytes_per_row,
                                              bool iosurface, uint32_t swizzle);
NmbTexture *nmb_heap_new_texture_swizzle(const NmbHeap *, const struct NmbTextureDescriptor *, uint64_t offset, uint32_t swizzle);
/* functionConstantsDictionary (the bridge's abi/shader.rs; the frontend declares them weak). */
struct NmbFunctionConstantInfo { uint64_t data_type, index, required; };
int64_t nmb_function_constant_count(const NmbFunction *);
size_t nmb_function_constant_at(const NmbFunction *, uint32_t index, struct NmbFunctionConstantInfo *info, char *name, size_t size);
/* The GPU readback tool (the bridge's stat.rs): its line sink and a command buffer's label (both weak in the plug-in). */
void nmb_gpu_stat_sink(void (*)(const char *));
void nmb_command_buffer_set_label(NmbCommandBuffer *, const char *);
static char stat_lines[1 << 16];
static void stat_line(const char *line) {
    printf("     %s\n", line);
    size_t used = strlen(stat_lines);
    snprintf(stat_lines + used, sizeof stat_lines - used, "%s\n", line);
}
#define CHECK(cond, ...) do { int ok_ = (cond); printf(ok_ ? "ok   " : "FAIL "); failures += !ok_; printf(__VA_ARGS__); \
    if (!ok_) { printf(" (%s)", nmb_last_error()); } printf("\n"); } while (0)

static void released(void *context, void *pointer, uint64_t length) {
    (void)pointer; (void)length;
    *(int *)context = 1;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: abi_smoke DRIVER [CACHE]\n");
        return 2;
    }
    /* The readback tool on, before the first command buffer reads its variables: every dispatch of the command buffer
     * labelled abi-smoke, and every render pass of colored_fragment. */
    setenv("METAL2VULKAN_GPU_STAT_LABELS", "abi-smoke", 1);
    setenv("METAL2VULKAN_GPU_STAT_KERNELS", "colored_frag*", 1);
    nmb_gpu_stat_sink(stat_line);
    NmbDevice *device = nmb_device_open(argv[1], argc > 2 ? argv[2] : "/tmp");
    CHECK(device != NULL, "nmb_device_open");
    if (!device) return 1;
    char name[128];
    nmb_device_name(device, name, sizeof name);
    printf("     device %s, maxBufferLength %llu\n", name, (unsigned long long)nmb_device_max_buffer_length(device));

    /* Device answers: every selector the frontend installs. */
    unsigned answered = 0, refused = 0;
    uint32_t kind = 0;
    for (size_t i = 0; nmb_device_answer_selector(i, &kind); i++) {
        uint64_t v = 0;
        const char *sel = nmb_device_answer_selector(i, &kind);
        uint64_t arg = kind == NMB_ANSWER_COUNT_ARG ? 70 /* RGBA8Unorm */ : kind == NMB_ANSWER_FLAG_ARG ? 1 : 0;
        if (nmb_device_answer(device, sel, arg, &v)) answered++; else refused++;
    }
    uint64_t family = 0;
    CHECK(nmb_device_answer(device, "supportsFamily:", 1003, &family) && family == 1 && refused == 0,
          "supportsFamily:Apple3 (%u answered, %u without an answer)", answered, refused);
    uint64_t lin_align = 0;
    /* METAL2VULKAN_SURFACE_ROW_ALIGN=64 (OneiOS 2026-12-13, docs/gpu.md 5.20): Turnip's explicit linear rows, 64 bytes for a
       texel of 4 bytes or less, 128 for 8; 16 everywhere without it. */
    const char *row_align = getenv("METAL2VULKAN_SURFACE_ROW_ALIGN");
    const int align64 = row_align && !strcmp(row_align, "64");
    uint64_t surface_align = 0, wide_align = 0;
    CHECK(nmb_device_answer(device, "iosurfaceTextureAlignmentBytes", 0, &surface_align) &&
          surface_align == (align64 ? 64 : 16) &&
          nmb_device_answer(device, "minimumLinearTextureAlignmentForPixelFormat:", 115 /* RGBA16Float */, &wide_align) &&
          wide_align == (align64 ? 128 : 16) &&
          nmb_device_linear_bytes_per_row(device, 10 /* R8Unorm */, 475) == (align64 ? 512 : 480),
          "row alignment answers (surface_align %s): iosurfaceTextureAlignmentBytes=%llu, RGBA16Float=%llu, R8Unorm 475 -> %llu",
          align64 ? "64" : "16", (unsigned long long)surface_align, (unsigned long long)wide_align,
          (unsigned long long)nmb_device_linear_bytes_per_row(device, 10, 475));
    CHECK(nmb_device_answer(device, "minimumLinearTextureAlignmentForPixelFormat:", 80 /* BGRA8Unorm */, &lin_align) && lin_align == (align64 ? 64 : 16) &&
          nmb_device_linear_bytes_per_row(device, 80, 1440) == 5760 &&
          !nmb_device_answer(device, "minimumLinearTextureAlignmentForPixelFormat:", 260 /* Depth32Float_Stencil8 */, &lin_align),
          "minimumLinearTextureAlignmentForPixelFormat: BGRA8Unorm=%llu (1440->5760), depth refused", (unsigned long long)lin_align);
    uint64_t ycbcr = 0, ycbcr_packed = 0, ycbcr12 = 1, cubic_flag = 1, fb_bits = 0, lossy = 1;
    CHECK(nmb_device_answer(device, "supportsYCBCRFormats", 0, &ycbcr) && ycbcr == 1 &&
          nmb_device_answer(device, "supportsYCBCRPackedFormats", 0, &ycbcr_packed) && ycbcr_packed == 1 &&
          nmb_device_answer(device, "supportsYCBCRFormats12", 0, &ycbcr12) && ycbcr12 == 0 &&
          nmb_device_answer(device, "supportsFloat16BCubicFiltering", 0, &cubic_flag) && cubic_flag == 0 &&
          nmb_device_answer(device, "maxFramebufferStorageBits", 0, &fb_bits) && fb_bits >= 256 &&
          nmb_device_answer(device, "supportsLossyCompression", 0, &lossy) && lossy == 0,
          "device answers: YCBCR/cubic/maxFramebufferStorageBits=%llu/supportsLossyCompression=%llu",
          (unsigned long long)fb_bits, (unsigned long long)lossy);

    /* Buffers: a small one (a slab slot), a large one (a block), one with bytes. */
    NmbBuffer *small = nmb_buffer_new(device, 100, 0, NULL);
    NmbBuffer *large = nmb_buffer_new(device, 1 << 20, 0, NULL);
    uint32_t words[4] = {1, 2, 3, 4};
    NmbBuffer *with = nmb_buffer_new(device, sizeof words, 0, words);
    CHECK(small && large && with && nmb_buffer_length(small) == 100 && nmb_buffer_contents(with) &&
          !memcmp(nmb_buffer_contents(with), words, sizeof words) && ((uint8_t *)nmb_buffer_contents(small))[99] == 0,
          "nmb_buffer_new small, large, with bytes (zeroed, copied)");
    CHECK(nmb_buffer_gpu_address(small) && nmb_buffer_gpu_address(small) % 256 == 0, "small buffer GPU address %#llx",
          (unsigned long long)nmb_buffer_gpu_address(small));

    /* No-copy buffer with its deallocator (including a non-4096-multiple length within mapped pages). */
    void *pages = mmap(NULL, 1 << 16, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
    int was_released = 0;
    NmbBuffer *nocopy = nmb_buffer_new_no_copy_releasing(device, pages, 52224, 0, released, &was_released);
    CHECK(nocopy && nmb_buffer_contents(nocopy) == pages && nmb_buffer_length(nocopy) == 52224, "nmb_buffer_new_no_copy_releasing (52224 bytes)");
    {
        /* An import's bytes against those at the last look (the frontend's rule for a surface it would announce as
           written, METAL2VULKAN_SURFACE_BYTES_COMPARED=1): 1 at the first look, 0 while they stand, 1 after one byte
           moved and 0 again, 1 whatever they are past the limit. */
        extern uint32_t nmb_buffer_host_bytes_moved(NmbBuffer *, uint64_t);
        uint32_t moved[5];
        moved[0] = nocopy ? nmb_buffer_host_bytes_moved(nocopy, 1 << 20) : 9;
        moved[1] = nocopy ? nmb_buffer_host_bytes_moved(nocopy, 1 << 20) : 9;
        ((uint8_t *)pages)[52223] ^= 1;
        moved[2] = nocopy ? nmb_buffer_host_bytes_moved(nocopy, 1 << 20) : 9;
        moved[3] = nocopy ? nmb_buffer_host_bytes_moved(nocopy, 1 << 20) : 9;
        moved[4] = nocopy ? nmb_buffer_host_bytes_moved(nocopy, 4096) : 9;
        ((uint8_t *)pages)[52223] ^= 1;
        CHECK(moved[0] == 1 && moved[1] == 0 && moved[2] == 1 && moved[3] == 0 && moved[4] == 1,
              "an import's bytes against the last look (%u %u %u %u, past the limit %u)", moved[0], moved[1], moved[2],
              moved[3], moved[4]);
    }

    /* Compute through the ABI: the fixture's scale_and_offset. */
    size_t air_length = 0;
    const void *air = nmb_fixture_air(&air_length);
    NmbLibrary *library = nmb_library_new(device, air, air_length, true);
    CHECK(library && nmb_library_function_count(library) > 0, "nmb_library_new (fixture, %u functions)", library ? nmb_library_function_count(library) : 0);
    NmbFunction *kernel = nmb_function_new(library, "scale_and_offset");
    CHECK(kernel && nmb_function_type(kernel) == 3, "nmb_function_new, type kernel");
    CHECK(kernel && nmb_function_constant_count(kernel) == 0, "nmb_function_constant_count (scale_and_offset declares none)");
    {
        /* CMCapture's SoftISP reads functionConstantsDictionary before it gives any value (iOS: err=-73633 at <>:396 when nil). */
        size_t fc_length = 0;
        const void *fc_air = nmb_function_constant_air(&fc_length);
        NmbLibrary *fc_library = fc_air ? nmb_library_new(device, fc_air, fc_length, true) : NULL;
        NmbFunction *fc = fc_library ? nmb_function_new(fc_library, "fcfold") : NULL;
        struct NmbFunctionConstantInfo info = {0, 0, 0};
        char fc_name[32] = "";
        const int64_t fc_count = fc ? nmb_function_constant_count(fc) : -1;
        const size_t fc_name_length = fc_count == 1 ? nmb_function_constant_at(fc, 0, &info, fc_name, sizeof fc_name) : 0;
        CHECK(fc_count == 1 && fc_name_length == 4 && !strcmp(fc_name, "mode") && info.data_type == 29 && info.index == 0 && info.required == 1,
              "nmb_function_constant_count/at (fcfold: %lld, %s type %llu index %llu required %llu)", (long long)fc_count, fc_name,
              (unsigned long long)info.data_type, (unsigned long long)info.index, (unsigned long long)info.required);
        CHECK(fc && nmb_function_constant_at(fc, 1, &info, fc_name, sizeof fc_name) == 0, "nmb_function_constant_at past the end refused");
        if (fc) nmb_function_release(fc);
        if (fc_library) nmb_library_release(fc_library);
    }
    NmbComputePipeline *pipeline = nmb_compute_pipeline_new(device, kernel);
    CHECK(pipeline && nmb_compute_pipeline_max_threads(pipeline) > 0, "nmb_compute_pipeline_new (max threads %llu, width %llu)",
          pipeline ? (unsigned long long)nmb_compute_pipeline_max_threads(pipeline) : 0,
          pipeline ? (unsigned long long)nmb_compute_pipeline_execution_width(pipeline) : 0);
    enum { N = 256 };
    float in[N];
    for (int i = 0; i < N; i++) in[i] = (float)i;
    NmbBuffer *input = nmb_buffer_new(device, sizeof in, 0, in);
    NmbBuffer *output = nmb_buffer_new(device, sizeof in, 0, NULL);
    NmbQueue *queue = nmb_queue_new(device);
    NmbCommandBuffer *cb = nmb_command_buffer_new(queue);
    nmb_command_buffer_set_label(cb, "abi-smoke");
    NmbEncoder *enc = nmb_compute_encoder_new(cb);
    float scale = 2.0f;
    uint64_t grid[3] = {N, 1, 1}, group[3] = {64, 1, 1};
    int encoded = enc && nmb_compute_set_pipeline(enc, pipeline) && nmb_encoder_set_buffer(enc, 0, input, 0, 0) &&
                  nmb_encoder_set_buffer(enc, 0, output, 0, 1) && nmb_encoder_set_bytes(enc, 0, &scale, sizeof scale, 2) &&
                  nmb_compute_dispatch(enc, grid, group, true) && nmb_encoder_end(enc);
    CHECK(encoded, "compute encoder: pipeline, buffers, bytes, dispatch, end");
    CHECK(nmb_command_buffer_uses_buffer(cb, input) == 1 && nmb_command_buffer_uses_buffer(cb, large) == 0, "nmb_command_buffer_uses_buffer");
    CHECK(nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0 && nmb_command_buffer_status(cb) == 4,
          "commit, wait, status completed");
    const float *out = nmb_buffer_contents(output);
    int bad = 0;
    for (int i = 0; i < N; i++) bad += out[i] != 3.0f * i;
    CHECK(bad == 0, "compute results (%d of %d wrong)", bad, N);
    CHECK(strstr(stat_lines, "\"abi-smoke\" #1 compute scale_and_offset (threads 256x1x1, threadgroup 64x1x1)") &&
          strstr(stat_lines, "buf 1 len 1024 at 0 (1024 bytes read): f32 mean 382.500 min 0.000 max 765.000 (finite 256") != NULL,
          "readback tool: the labelled command buffer's dispatch said, its output's mean 382.5");
    CHECK(nmb_command_buffer_gpu_time(cb, true) >= nmb_command_buffer_gpu_time(cb, false), "GPU times %.6f .. %.6f",
          nmb_command_buffer_gpu_time(cb, false), nmb_command_buffer_gpu_time(cb, true));
    nmb_command_buffer_release(cb);

    /* setImageblockWidth:height: (rt's set_imageblock_size): a power-of-two size of at most 1024 cells is taken, Metal's
     * refusals are refused, and a dispatch of a kernel that reaches no imageblock runs as before. */
    {
        cb = nmb_command_buffer_new(queue);
        enc = cb ? nmb_compute_encoder_new(cb) : NULL;
        int taken = enc && nmb_compute_set_imageblock_size(enc, 32, 32);
        int refused = enc && !nmb_compute_set_imageblock_size(enc, 3, 5) && !nmb_compute_set_imageblock_size(enc, 64, 32);
        int ran = enc && nmb_compute_set_pipeline(enc, pipeline) && nmb_encoder_set_buffer(enc, 0, input, 0, 0) &&
                  nmb_encoder_set_buffer(enc, 0, output, 0, 1) && nmb_encoder_set_bytes(enc, 0, &scale, sizeof scale, 2) &&
                  nmb_compute_set_imageblock_size(enc, 16, 16) && nmb_compute_dispatch(enc, grid, group, true) &&
                  nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0 &&
                  nmb_command_buffer_status(cb) == 4;
        CHECK(taken && refused && ran, "nmb_compute_set_imageblock_size: 32x32 taken, 3x5 and 64x32 refused, a dispatch after 16x16 runs");
        nmb_command_buffer_release(cb);
    }

    /* A render pass through the ABI's descriptors: the fixture's colored quad into a texture, read back with getBytes. */
    NmbFunction *vf = nmb_function_new(library, "colored_vertex"), *ff = nmb_function_new(library, "colored_fragment");
    struct NmbRenderPipelineDescriptor rd;
    memset(&rd, 0, sizeof rd);
    rd.vertex = vf;
    rd.fragment = ff;
    rd.colors[0].format = 70; /* RGBA8Unorm */
    rd.colors[0].write_mask = 15;
    rd.colors[0].source_rgb = 1; rd.colors[0].source_alpha = 1; /* One */
    rd.samples = 1;
    rd.topology = 3; /* triangle */
    rd.rasterization = 1;
    NmbRenderPipeline *rp = nmb_render_pipeline_new(device, &rd);
    CHECK(rp != NULL, "nmb_render_pipeline_new");
    NmbReflection *reflection = nmb_render_pipeline_reflection(&rd);
    CHECK(reflection && strstr(nmb_reflection_json(reflection), "\"vertex\":["), "nmb_render_pipeline_reflection");
    struct NmbTextureDescriptor td;
    memset(&td, 0, sizeof td);
    td.type = 2; td.format = 70; td.width = 8; td.height = 8; td.depth = 1; td.levels = 1; td.samples = 1; td.array_length = 1;
    td.usage = 1 | 4; /* shader read, render target */
    NmbTexture *target = nmb_texture_new(device, &td);
    CHECK(target && nmb_texture_resource_id(target) != 0, "nmb_texture_new (resource id %#llx)", target ? (unsigned long long)nmb_texture_resource_id(target) : 0);
    /* Depth/stencil render-target-only texture: not reached by shaders, takes no texture index. */
    struct NmbTextureDescriptor dtd = td;
    dtd.format = 260; /* Depth32Float_Stencil8 */
    dtd.usage = 4;    /* RenderTarget only */
    dtd.options = 2 << 4; /* Private */
    NmbTexture *depth_rt = nmb_texture_new(device, &dtd);
    CHECK(depth_rt != NULL, "nmb_texture_new Depth32Float_Stencil8 RenderTarget-only (unreached, no index)");
    nmb_texture_release(depth_rt);
    struct NmbTextureDescriptor back;
    nmb_texture_describe(target, &back);
    CHECK(back.width == 8 && back.format == 70 && back.usage == 5, "nmb_texture_describe");
    float positions[12] = {-1, 1, 0, 1, -1, 0, 0, 1, 0, 0, -1, 0};
    float colors[24];
    for (int i = 0; i < 6; i++) { colors[4 * i] = 1; colors[4 * i + 1] = 0.2f; colors[4 * i + 2] = 0; colors[4 * i + 3] = 1; }
    NmbBuffer *pb = nmb_buffer_new(device, sizeof positions, 0, positions), *colb = nmb_buffer_new(device, sizeof colors, 0, colors);
    struct NmbRenderPassDescriptor pass;
    memset(&pass, 0, sizeof pass);
    pass.colors[0].texture = target;
    pass.colors[0].load = 2; /* clear */
    pass.colors[0].store = 1;
    pass.colors[0].clear[2] = 1; pass.colors[0].clear[3] = 1;
    pass.width = 8; pass.height = 8; pass.array_length = 1; pass.samples = 1;
    cb = nmb_command_buffer_new(queue);
    enc = nmb_render_encoder_new(cb, &pass);
    double viewport[6] = {0, 0, 8, 8, 0, 1};
    encoded = enc && nmb_render_set_pipeline(enc, rp) && nmb_render_set_viewport(enc, viewport) &&
              nmb_encoder_set_buffer(enc, 1, pb, 0, 0) && nmb_encoder_set_buffer(enc, 1, colb, 0, 1) &&
              nmb_render_draw(enc, 3, 0, 6, 1, 0) && nmb_encoder_end(enc);
    CHECK(encoded, "render encoder: pipeline, viewport, vertex buffers, draw, end");
    CHECK(nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 0) == 0 && nmb_command_buffer_status(cb) == 4, "render committed and completed");
    uint8_t texels[8 * 8 * 4];
    uint64_t region[6] = {0, 0, 0, 8, 8, 1};
    CHECK(nmb_texture_get_bytes(target, texels, 32, 256, sizeof texels, region, 0, 0), "nmb_texture_get_bytes");
    bad = 0;
    for (int y = 0; y < 8; y++)
        for (int x = 0; x < 8; x++) {
            const uint8_t *t = texels + y * 32 + x * 4;
            int inside = x < 4 && y < 4;
            bad += inside ? !(t[0] == 255 && t[1] == 51 && t[2] == 0) : !(t[0] == 0 && t[1] == 0 && t[2] == 255);
        }
    CHECK(bad == 0, "render texels (%d of 64 wrong)", bad);
    CHECK(strstr(stat_lines, "render pass of colored_fragment: w att 0 RGBA8Unorm 8x8 R8G8B8A8_UNORM: mean 0.250 0.050 0.750 1.000") != NULL,
          "readback tool: the render pass of colored_fragment said, a quarter red");
    nmb_command_buffer_release(cb);

    /* Memoryless textures (m2v_memoryless_counts, the GL row), with oneios-memoryless-shared=1: three of one descriptor
     * share one image, lane 0; a pass naming two of them renders the second into a lane of its own, made then; a pass
     * naming one again makes none; the last release lets the lanes go. */
    {
        extern size_t m2v_memoryless_counts(uint64_t *out, size_t count);
        setenv("METAL2VULKAN_MEMORYLESS_SHARED", "1", 1); /* off by default; read once, at the first memoryless use */
        uint64_t ml0[9] = {0}, ml1[9] = {0}, ml2[9] = {0}, ml3[9] = {0};
        CHECK(m2v_memoryless_counts(ml0, 9) == 9 && ml0[8] == 1, "m2v_memoryless_counts: 9 words, sharing on");
        struct NmbTextureDescriptor mtd = td;
        mtd.usage = 4;        /* RenderTarget only */
        mtd.options = 3 << 4; /* Memoryless */
        NmbTexture *m1 = nmb_texture_new(device, &mtd), *m2 = nmb_texture_new(device, &mtd), *m3 = nmb_texture_new(device, &mtd);
        m2v_memoryless_counts(ml1, 9);
        CHECK(m1 && m2 && m3 && ml1[0] - ml0[0] == 3 && ml1[1] - ml0[1] == 2 && ml1[4] - ml0[4] == 3 &&
                  ml1[6] - ml0[6] == 1 && ml1[7] - ml0[7] == 8 * 8 * 4 && ml1[5] - ml0[5] == 3 * 8 * 8 * 4,
              "memoryless: 3 handles (%llu), 2 shared (%llu), 1 image (%llu) of %llu bytes",
              (unsigned long long)(ml1[0] - ml0[0]), (unsigned long long)(ml1[1] - ml0[1]),
              (unsigned long long)(ml1[6] - ml0[6]), (unsigned long long)(ml1[7] - ml0[7]));
        struct NmbRenderPassDescriptor mp;
        memset(&mp, 0, sizeof mp);
        mp.colors[0].texture = target; mp.colors[0].load = 2; mp.colors[0].store = 1; mp.colors[0].clear[3] = 1;
        mp.colors[1].texture = m1; mp.colors[1].load = 2; mp.colors[1].store = 0;
        mp.colors[2].texture = m2; mp.colors[2].load = 0; mp.colors[2].store = 0;
        mp.width = 8; mp.height = 8; mp.array_length = 1; mp.samples = 1;
        cb = nmb_command_buffer_new(queue);
        enc = nmb_render_encoder_new(cb, &mp);
        CHECK(enc && nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 0) == 0 &&
                  nmb_command_buffer_status(cb) == 4,
              "memoryless: a pass of two of one descriptor completed");
        nmb_command_buffer_release(cb);
        m2v_memoryless_counts(ml2, 9);
        CHECK(ml2[2] - ml0[2] == 1 && ml2[6] - ml0[6] == 2 && ml2[3] == ml0[3],
              "memoryless: the second texture in the pass took lane 1 (lanes %llu, extra %llu, kept %llu)",
              (unsigned long long)(ml2[6] - ml0[6]), (unsigned long long)(ml2[2] - ml0[2]),
              (unsigned long long)(ml2[3] - ml0[3]));
        mp.colors[2].texture = NULL;
        mp.colors[1].texture = m3;
        mp.colors[1].store = 1; /* Metal allows no store: counted */
        cb = nmb_command_buffer_new(queue);
        enc = nmb_render_encoder_new(cb, &mp);
        CHECK(enc && nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 0) == 0,
              "memoryless: a pass of one");
        nmb_command_buffer_release(cb);
        m2v_memoryless_counts(ml2, 9);
        CHECK(ml2[2] - ml0[2] == 1 && ml2[6] - ml0[6] == 2 && ml2[3] - ml0[3] == 1,
              "memoryless: one texture again made no lane, its store counted");
        nmb_texture_release(m1);
        nmb_texture_release(m2);
        nmb_texture_release(m3);
        m2v_memoryless_counts(ml3, 9);
        CHECK(ml3[4] == ml0[4] && ml3[5] == ml0[5] && ml3[6] == ml0[6] && ml3[7] == ml0[7],
              "memoryless: the last release let the lanes go (live %llu, lanes %llu)", (unsigned long long)ml3[4],
              (unsigned long long)ml3[6]);
    }

    /* replaceRegion and back. */
    uint8_t pattern[8 * 8 * 4];
    for (size_t i = 0; i < sizeof pattern; i++) pattern[i] = (uint8_t)i;
    CHECK(nmb_texture_replace(target, region, 0, 0, pattern, 32, 256, sizeof pattern) &&
          nmb_texture_get_bytes(target, texels, 32, 256, sizeof texels, region, 0, 0) && !memcmp(pattern, texels, sizeof texels),
          "nmb_texture_replace, read back");

    /* A view, a heap and its buffer and texture, a sampler, a depth/stencil state, an argument encoder, events, a fence. */
    uint64_t levels[2] = {0, 1}, slices[2] = {0, 1};
    NmbTexture *view = nmb_texture_new_view(target, 71 /* RGBA8Unorm_sRGB */, 2, levels, slices, false);
    CHECK(view != NULL, "nmb_texture_new_view");
    NmbHeap *heap = nmb_heap_new(device, 0, 4 << 20, 2 << 4 /* private */);
    NmbBuffer *hb = heap ? nmb_heap_new_buffer(heap, 4096, 2 << 4, UINT64_MAX) : NULL;
    NmbTexture *ht = heap ? nmb_heap_new_texture(heap, &td, UINT64_MAX) : NULL;
    CHECK(heap && hb && ht && nmb_heap_used_size(heap) > 4096, "heap, its buffer and texture (used %llu of %llu)",
          heap ? (unsigned long long)nmb_heap_used_size(heap) : 0, heap ? (unsigned long long)nmb_heap_size(heap) : 0);
    uint64_t sa[2] = {0, 0};
    CHECK(nmb_device_heap_texture_size_and_align(device, &td, sa) && sa[0] % sa[1] == 0, "heapTextureSizeAndAlign %llu, %llu",
          (unsigned long long)sa[0], (unsigned long long)sa[1]);
    struct NmbSamplerDescriptor sd;
    memset(&sd, 0, sizeof sd);
    sd.normalized = 1; sd.max_anisotropy = 1; sd.lod_max = 1000;
    NmbSampler *sampler = nmb_sampler_new(device, &sd);
    CHECK(sampler && nmb_sampler_resource_id(sampler), "nmb_sampler_new");
    struct NmbSamplerDescriptor csd = sd;
    csd.min_filter = 2; csd.mag_filter = 2; /* MTLSamplerMinMagFilterBicubic -> clamped to Linear */
    NmbSampler *cubic_sampler = nmb_sampler_new(device, &csd);
    CHECK(cubic_sampler && nmb_sampler_resource_id(cubic_sampler), "nmb_sampler_new cubic clamped to linear");
    nmb_sampler_release(cubic_sampler);
    struct NmbDepthStencilDescriptor dd;
    memset(&dd, 0, sizeof dd);
    dd.compare = 7; dd.front.compare = 7; dd.back.compare = 7; dd.front.read_mask = dd.back.read_mask = 0xff;
    NmbDepthStencil *ds = nmb_depth_stencil_new(device, &dd);
    CHECK(ds != NULL, "nmb_depth_stencil_new");
    NmbArgumentDescriptor args[2] = {{60 /* pointer */, 0, 0, 0, 2, 0}, {58 /* texture */, 1, 0, 0, 2, 0}};
    NmbArgumentEncoder *ae = nmb_argument_encoder_new(device, args, 2);
    NmbBuffer *ab = ae ? nmb_buffer_new(device, nmb_argument_encoder_encoded_length(ae), 0, NULL) : NULL;
    int argued = ae && ab && nmb_argument_encoder_set_argument_buffer(ae, ab, 0, 0) && nmb_argument_encoder_set_buffer(ae, large, 16, 0) &&
                 nmb_argument_encoder_set_texture(ae, target, 1);
    const uint64_t *aw = ab ? nmb_buffer_contents(ab) : NULL;
    CHECK(argued && aw[0] == nmb_buffer_gpu_address(large) + 16 && aw[1] == nmb_texture_resource_id(target),
          "argument encoder (length %llu): a buffer's address, a texture's resource id", ae ? (unsigned long long)nmb_argument_encoder_encoded_length(ae) : 0);
    NmbEvent *event = nmb_event_new(device, true);
    cb = nmb_command_buffer_new(queue);
    CHECK(event && nmb_command_buffer_signal_event(cb, event, 7) && nmb_command_buffer_commit(cb) && nmb_shared_event_wait(event, 7, 10000) &&
          nmb_shared_event_value(event) == 7, "shared event signaled by a command buffer");
    nmb_command_buffer_wait(cb, 0);
    nmb_command_buffer_release(cb);
    NmbFence *fence = nmb_fence_new(device);
    CHECK(fence != NULL, "nmb_fence_new");

    /* Blit: fill, copy buffer to buffer, texture to buffer. */
    cb = nmb_command_buffer_new(queue);
    enc = nmb_blit_encoder_new(cb);
    uint64_t origin[3] = {0, 0, 0}, size[3] = {8, 8, 1};
    encoded = enc && nmb_blit_fill_buffer(enc, large, 0, 4096, 0x5a) && nmb_blit_copy_buffer(enc, large, 0, small, 0, 64) &&
              nmb_blit_texture_to_buffer(enc, target, 0, 0, origin, size, output, 0, 32, 256, 0) && nmb_encoder_end(enc);
    CHECK(encoded && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 0) == 0 &&
          ((uint8_t *)nmb_buffer_contents(small))[63] == 0x5a && !memcmp(nmb_buffer_contents(output), pattern, 256),
          "blit: fill, buffer copy, texture to buffer");
    nmb_command_buffer_release(cb);

    /* Two-plane YCbCr / RGB over a surface (rt patch 0011): YCBCR8_420_2P, YCBCR8_420_2P_sRGB, RGB8_420_2P, YCBCR10_420_2P. */
    {
        /* 4x4 luma (row stride 16) + 2x2 chroma (offset 64, row stride 16): pure white (Y=235, Cb=128, Cr=128) in BT.709 video range. */
        uint8_t nv12[128];
        memset(nv12, 0, sizeof nv12);
        for (int y = 0; y < 4; y++) memset(nv12 + y * 16, 235, 4);
        for (int y = 0; y < 2; y++)
            for (int x = 0; x < 2; x++) {
                nv12[64 + y * 16 + x * 2] = 128;
                nv12[64 + y * 16 + x * 2 + 1] = 128;
            }
        NmbBuffer *ysurf = nmb_buffer_new(device, sizeof nv12, 0, nv12);
        struct NmbTextureDescriptor ytd;
        memset(&ytd, 0, sizeof ytd);
        ytd.type = 2; ytd.format = 500; /* YCBCR8_420_2P */
        ytd.width = 4; ytd.height = 4; ytd.depth = 1; ytd.levels = 1; ytd.samples = 1; ytd.array_length = 1;
        ytd.usage = 1; /* shader read */
        NmbTexture *ytex = nmb_texture_new_on_surface(ysurf, &ytd, 0, 16, 0x34323076u /* '420v' */, 0, 4, 4, 64, 16);
        struct NmbTextureDescriptor yback;
        if (ytex) nmb_texture_describe(ytex, &yback);
        CHECK(ytex && nmb_texture_resource_id(ytex) != 0 && yback.format == 500, "nmb_texture_new_on_surface YCBCR8_420_2P");
        /* Blit the YCbCr texture into a buffer so the compute conversion runs on commit. */
        NmbBuffer *yread = nmb_buffer_new(device, 4 * 4 * 8, 0, NULL); /* RGBA16Float = 8 bytes/texel */
        cb = nmb_command_buffer_new(queue);
        enc = nmb_blit_encoder_new(cb);
        uint64_t yo[3] = {0, 0, 0}, ys[3] = {4, 4, 1};
        const uint16_t *yh = yread ? (const uint16_t *)nmb_buffer_contents(yread) : NULL;
        const char *ync = getenv("METAL2VULKAN_YCBCR_NARROW_CONVERTED");
        if (ync && !strcmp(ync, "1")) {
            /* rt 0058: an 8-bit converted format is held in RGB10A2Unorm, 4 bytes a texel: white is 1023 in each of
               red, green and blue (bits 0, 10, 20) and alpha 3, within 2 steps. */
            int yok = ytex && yread && enc &&
                      nmb_blit_texture_to_buffer(enc, ytex, 0, 0, yo, ys, yread, 0, 16, 64, 0) &&
                      nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0;
            const uint32_t *yw = (const uint32_t *)yh;
            int ygood = yok && yw;
            for (int i = 0; ygood && i < 16; i++)
                ygood = (yw[i] & 1023) >= 1021 && ((yw[i] >> 10) & 1023) >= 1021 && ((yw[i] >> 20) & 1023) >= 1021 &&
                        (yw[i] >> 30) == 3;
            CHECK(ygood, "YCBCR8_420_2P held in RGB10A2Unorm: white=%#x", yw ? yw[0] : 0);
        } else {
            int yok = ytex && yread && enc &&
                      nmb_blit_texture_to_buffer(enc, ytex, 0, 0, yo, ys, yread, 0, 32, 128, 0) &&
                      nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0;
            /* IEEE 754 half 1.0 = 0x3c00; BT.709 video white (Y=235, Cb=Cr=128) converts to ~1.0 (0x3bff..0x3c01). */
            int ygood = yok && yh && yh[0] >= 0x3bf0 && yh[0] <= 0x3c10 && yh[1] >= 0x3bf0 && yh[1] <= 0x3c10 &&
                        yh[2] >= 0x3bf0 && yh[2] <= 0x3c10 && yh[3] == 0x3c00;
            CHECK(ygood, "YCBCR8_420_2P GPU compute conversion white=(%#x,%#x,%#x,%#x)",
                  yh ? yh[0] : 0, yh ? yh[1] : 0, yh ? yh[2] : 0, yh ? yh[3] : 0);
        }
        nmb_command_buffer_release(cb);

        /* The two-plane textures' ring (METAL2VULKAN_YCBCR_RING=N, the bridge's texture.rs): six RGB8_420_2P textures over
           six surfaces of their own luma, each read in turn, twice. With a ring of 2 the images of the surfaces not used
           last go (pk) and are made again at the second round (rm), each texture keeps its resource id, and every read
           is its own surface's luma both times; without a ring nothing is let go. */
        {
            extern size_t m2v_memory_census(uint64_t *out, size_t count);
            const char *rv = getenv("METAL2VULKAN_YCBCR_RING");
            long ring = rv ? strtol(rv, NULL, 10) : 0;
            NmbBuffer *rs[6];
            NmbTexture *rx[6];
            uint64_t ids[6];
            uint8_t first[6][64];
            int good = 1;
            struct NmbTextureDescriptor rd = ytd;
            rd.format = 540;
            for (int i = 0; i < 6; i++) {
                uint8_t planes[128];
                memset(planes, 128, sizeof planes);
                for (int y = 0; y < 4; y++) memset(planes + y * 16, 40 + 30 * i, 4);
                rs[i] = nmb_buffer_new(device, sizeof planes, 0, planes);
                rx[i] = rs[i] ? nmb_texture_new_on_surface(rs[i], &rd, 0, 16, 0x34323066u /* '420f' */, 0, 4, 4, 64, 16) : NULL;
                ids[i] = rx[i] ? nmb_texture_resource_id(rx[i]) : 0;
                good = good && rx[i] && ids[i];
            }
            for (int round = 0; good && round < 2; round++) {
                for (int i = 0; good && i < 6; i++) {
                    NmbCommandBuffer *rc = nmb_command_buffer_new(queue);
                    NmbEncoder *re = nmb_blit_encoder_new(rc);
                    good = re && nmb_blit_texture_to_buffer(re, rx[i], 0, 0, yo, ys, yread, 0, 32, 128, 0) &&
                           nmb_encoder_end(re) && nmb_command_buffer_commit(rc) && nmb_command_buffer_wait(rc, 10000) == 0;
                    /* The image's texels (RGBA16Float, or RGBA8Unorm with rt 0049's narrow images) hold the surface's
                       luma code: each surface's own, and the same at both rounds. */
                    if (round == 0) memcpy(first[i], yh, sizeof first[i]);
                    good = good && !memcmp(first[i], yh, sizeof first[i]) &&
                           (i == 0 || memcmp(first[i], first[i - 1], sizeof first[i])) &&
                           nmb_texture_resource_id(rx[i]) == ids[i];
                    nmb_command_buffer_release(rc);
                }
            }
            uint64_t census[24];
            memset(census, 0, sizeof census);
            size_t words = m2v_memory_census(census, 24);
            /* A ring of 1 or 2 lets go at least 4 of the 6 at each round and makes them again at the second; a wider
               one may hold all six; none lets nothing go. */
            int counted = ring <= 0 ? census[21] == 0 && census[22] == 0 : ring > 2 || (census[21] >= 8 && census[22] >= 4);
            CHECK(good && words == 24 && counted,
                  "the two-plane ring of %ld: 6 surfaces read twice each, %llu let go, %llu made again, %llu taken back",
                  ring, (unsigned long long)census[21], (unsigned long long)census[22], (unsigned long long)census[23]);
            /* The texture kinds census (m2v_texture_kinds, the GK rows): the six handles above are two-plane textures,
               and they leave the count at their release. */
            extern size_t m2v_texture_kinds(uint64_t *out, size_t count);
            uint64_t tk[20], after[20];
            memset(tk, 0, sizeof tk);
            memset(after, 0, sizeof after);
            size_t kw = m2v_texture_kinds(tk, 20);
            for (int i = 0; i < 6; i++) {
                if (rx[i]) nmb_texture_release(rx[i]);
                if (rs[i]) nmb_buffer_release(rs[i]);
            }
            m2v_texture_kinds(after, 20);
            /* The copied kinds (m2v_over_kinds, the GO rows): the two-plane textures read above are copies (listed
               under the format their converted image is held in), each kind listed once, and a reader that passes
               what it has read gets none again. */
            extern size_t m2v_over_kinds(size_t from, uint64_t *out, size_t count);
            uint64_t ok[64];
            memset(ok, 0, sizeof ok);
            size_t on = m2v_over_kinds(0, ok, 64);
            int listed = 0;
            for (size_t i = 0; i < on; i++) listed |= ok[4 * i] < 12 && ok[4 * i + 2] == ((4ull << 32) | 4);
            CHECK(on >= 1 && on <= 16 && listed && m2v_over_kinds(on, ok, 64) == 0,
                  "m2v_over_kinds: %zu kinds, the first cause %llu format %llu %llux%llu usage %llu", on,
                  (unsigned long long)ok[0], (unsigned long long)ok[1], (unsigned long long)(ok[2] >> 32),
                  (unsigned long long)(ok[2] & 0xffffffffu), (unsigned long long)ok[3]);
            CHECK(kw == 20 && tk[6] >= 6 && after[6] + 6 == tk[6] && tk[7] >= 6 * 4 * 4 * 4,
                  "m2v_texture_kinds: %llu two-plane handles of %llu bytes, %llu after six went; own %llu/%llu, targets %llu",
                  (unsigned long long)tk[6], (unsigned long long)tk[7], (unsigned long long)after[6],
                  (unsigned long long)tk[2], (unsigned long long)tk[3], (unsigned long long)tk[0]);
        }

        /* RGB8_420_2P (540): raw codes (Cr/255, Y/255, Cb/255, 1.0); with Cr=128 (~0.502 -> ~0x3804), Y=235 (~0.922 -> ~0x3b60), Cb=128. */
        ytd.format = 540;
        NmbTexture *rtex = nmb_texture_new_on_surface(ysurf, &ytd, 0, 16, 0x34323076u, 0, 4, 4, 64, 16);
        cb = nmb_command_buffer_new(queue);
        enc = nmb_blit_encoder_new(cb);
        int rok = rtex && enc &&
                  nmb_blit_texture_to_buffer(enc, rtex, 0, 0, yo, ys, yread, 0, 32, 128, 0) &&
                  nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0;
        int rgood = rok && yh && yh[0] >= 0x37f0 && yh[0] <= 0x3820 && yh[1] >= 0x3b40 && yh[1] <= 0x3b80 &&
                    yh[2] >= 0x37f0 && yh[2] <= 0x3820 && yh[3] == 0x3c00;
        const char *ycn = getenv("METAL2VULKAN_YCBCR_NARROW");
        if (ycn && !strcmp(ycn, "1")) {
            /* rt 0049's narrow code images: RGBA8Unorm, the codes themselves (Cr, Y, Cb, 255). */
            const uint8_t *yb = (const uint8_t *)yh;
            rgood = rok && yb && yb[0] == 128 && yb[1] == 235 && yb[2] == 128 && yb[3] == 255;
        }
        CHECK(rgood, "RGB8_420_2P GPU compute raw codes=(%#x,%#x,%#x,%#x)",
              yh ? yh[0] : 0, yh ? yh[1] : 0, yh ? yh[2] : 0, yh ? yh[3] : 0);
        nmb_command_buffer_release(cb);

        /* RGB10_420_2P_PACKED (546) over a 'p420' surface (rt patch 0069; zm184: backboardd's texture over the front video
         * preview's 10-bit HLG surfaces was refused): three 10-bit codes to a little-endian word at its bits 0, 10 and 20.
         * 4x4 luma of a code a texel (2 words a row, stride 16), 2x2 chroma pairs at 64 (flat Cb=600, Cr=300); a texel reads
         * its codes (Cr/1023, Y/1023, Cb/1023, 1): the RGB10A2Unorm word of them with the narrow code images, else halves. */
        {
            uint8_t p420[128];
            uint32_t pw[2];
            memset(p420, 0, sizeof p420);
            for (int y = 0; y < 4; y++) {
                pw[0] = pw[1] = 0;
                for (int x = 0; x < 4; x++) pw[x / 3] |= (uint32_t)(64 + x * 100 + y * 200) << (10 * (x % 3));
                memcpy(p420 + y * 16, pw, sizeof pw);
            }
            for (int y = 0; y < 2; y++) {
                pw[0] = 600u | 300u << 10 | 600u << 20; /* Cb, Cr, Cb */
                pw[1] = 300u;                           /* Cr */
                memcpy(p420 + 64 + y * 16, pw, sizeof pw);
            }
            NmbBuffer *psurf = nmb_buffer_new(device, sizeof p420, 0, p420);
            ytd.format = 546;
            NmbTexture *ptex = psurf ? nmb_texture_new_on_surface(psurf, &ytd, 0, 16, 0x70343230u /* 'p420' */, 0, 4, 4, 64, 16) : NULL;
            struct NmbTextureDescriptor pback;
            memset(&pback, 0, sizeof pback);
            if (ptex) nmb_texture_describe(ptex, &pback);
            CHECK(ptex && pback.format == 546, "nmb_texture_new_on_surface RGB10_420_2P_PACKED over a p420 surface");
            cb = nmb_command_buffer_new(queue);
            enc = nmb_blit_encoder_new(cb);
            const int pnarrow = ycn && !strcmp(ycn, "1");
            int pok = ptex && enc &&
                      nmb_blit_texture_to_buffer(enc, ptex, 0, 0, yo, ys, yread, 0, pnarrow ? 16 : 32, pnarrow ? 64 : 128, 0) &&
                      nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0;
            int pbad = 0;
            for (int i = 0; pok && i < 16; i++) {
                const uint32_t want[3] = {300, (uint32_t)(64 + (i % 4) * 100 + (i / 4) * 200), 600};
                uint32_t got[4];
                if (pnarrow) {
                    uint32_t w;
                    memcpy(&w, (const uint8_t *)yh + i * 4, 4);
                    got[0] = w & 1023; got[1] = (w >> 10) & 1023; got[2] = (w >> 20) & 1023; got[3] = (w >> 30) == 3;
                } else {
                    for (int c = 0; c < 4; c++) {
                        /* A half in [0, 1]: its value times 1023, rounded. */
                        const uint16_t h = yh[i * 4 + c];
                        const int e = h >> 10 & 31;
                        const double v = e == 0 ? (h & 1023) / 1024.0 / 16384.0
                                                : (1.0 + (h & 1023) / 1024.0) * (e >= 15 ? (double)(1 << (e - 15)) : 1.0 / (double)(1 << (15 - e)));
                        got[c] = (uint32_t)(v * 1023.0 + 0.5);
                    }
                    got[3] = got[3] == 1023;
                }
                if (got[0] != want[0] || got[1] != want[1] || got[2] != want[2] || !got[3]) {
                    if (!pbad) printf("  RGB10_420_2P_PACKED texel %d: (%u,%u,%u,%u), not (%u,%u,%u,1)\n", i, got[0], got[1], got[2], got[3], want[0], want[1], want[2]);
                    pbad++;
                }
            }
            CHECK(pok && !pbad, "RGB10_420_2P_PACKED over 'p420' reads its codes (%d of 16 texels off, %s image)", pbad,
                  pnarrow ? "RGB10A2Unorm" : "RGBA16Float");
            nmb_command_buffer_release(cb);
            if (ptex) nmb_texture_release(ptex);
            if (psurf) nmb_buffer_release(psurf);
        }

        /* YCBCR8_420_2P_sRGB (520): mid-gray Y=126 (~0.5 sRGB) -> linear ~0.214 (half ~0x32db). */
        uint8_t nv12_gray[128];
        memset(nv12_gray, 0, sizeof nv12_gray);
        for (int y = 0; y < 4; y++) memset(nv12_gray + y * 16, 126, 4);
        for (int y = 0; y < 2; y++)
            for (int x = 0; x < 2; x++) {
                nv12_gray[64 + y * 16 + x * 2] = 128;
                nv12_gray[64 + y * 16 + x * 2 + 1] = 128;
            }
        NmbBuffer *gsurf = nmb_buffer_new(device, sizeof nv12_gray, 0, nv12_gray);
        ytd.format = 520;
        NmbTexture *stex = nmb_texture_new_on_surface(gsurf, &ytd, 0, 16, 0x34323076u, 0, 4, 4, 64, 16);
        cb = nmb_command_buffer_new(queue);
        enc = nmb_blit_encoder_new(cb);
        int sok = stex && enc &&
                  nmb_blit_texture_to_buffer(enc, stex, 0, 0, yo, ys, yread, 0, 32, 128, 0) &&
                  nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0;
        /* sRGB 0.5 -> linear ~0.214 (IEEE half 0x3200..0x3380). */
        int sgood = sok && yh && yh[0] >= 0x3200 && yh[0] <= 0x3380 && yh[1] == yh[0] && yh[2] == yh[0] && yh[3] == 0x3c00;
        CHECK(sgood, "YCBCR8_420_2P_sRGB GPU compute mid-gray=(%#x,%#x,%#x,%#x)",
              yh ? yh[0] : 0, yh ? yh[1] : 0, yh ? yh[2] : 0, yh ? yh[3] : 0);
        nmb_command_buffer_release(cb);

        /* View of YCBCR8_420_2P (mid-gray gsurf) as YCBCR8_420_2P_sRGB (520): exercises storage descriptor on YCbCr view
         * and verifies sRGB conversion flags update on the view (rt 0011 fix). */
        ytd.format = 500;
        NmbTexture *gtex = nmb_texture_new_on_surface(gsurf, &ytd, 0, 16, 0x34323076u, 0, 4, 4, 64, 16);
        NmbTexture *yview = gtex ? nmb_texture_new_view(gtex, 520, 2, levels, slices, true) : NULL;
        cb = nmb_command_buffer_new(queue);
        enc = nmb_blit_encoder_new(cb);
        if (ync && !strcmp(ync, "1")) {
            /* rt 0058: the view is of the parent's RGB10A2Unorm image, whose 1023 steps hold the linear 0.214 as 219. */
            int yvok = yview && enc &&
                       nmb_blit_texture_to_buffer(enc, yview, 0, 0, yo, ys, yread, 0, 16, 64, 0) &&
                       nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0;
            const uint32_t *yw = (const uint32_t *)yh;
            uint32_t red = yw ? yw[0] & 1023 : 0;
            int yvgood = yvok && yw && red >= 205 && red <= 235 && ((yw[0] >> 10) & 1023) == red &&
                         ((yw[0] >> 20) & 1023) == red && (yw[0] >> 30) == 3;
            CHECK(yvgood, "nmb_texture_new_view of YCBCR8_420_2P as YCBCR8_420_2P_sRGB over RGB10A2Unorm=%#x", yw ? yw[0] : 0);
        } else {
            int yvok = yview && enc &&
                       nmb_blit_texture_to_buffer(enc, yview, 0, 0, yo, ys, yread, 0, 32, 128, 0) &&
                       nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0;
            int yvgood =
                yvok && yh && yh[0] >= 0x3200 && yh[0] <= 0x3380 && yh[1] == yh[0] && yh[2] == yh[0] && yh[3] == 0x3c00;
            CHECK(yvgood, "nmb_texture_new_view of YCBCR8_420_2P as YCBCR8_420_2P_sRGB GPU convert=(%#x,%#x,%#x,%#x)",
                  yh ? yh[0] : 0, yh ? yh[1] : 0, yh ? yh[2] : 0, yh ? yh[3] : 0);
        }
        nmb_command_buffer_release(cb);
        nmb_texture_release(gtex);

        /* Intra-encoder memory barriers on render and compute encoders. */
        cb = nmb_command_buffer_new(queue);
        enc = nmb_render_encoder_new(cb, &pass);
        int rb_ok = enc && nmb_render_set_pipeline(enc, rp) && nmb_render_set_viewport(enc, viewport) &&
                    nmb_encoder_set_buffer(enc, 1, pb, 0, 0) && nmb_encoder_set_buffer(enc, 1, colb, 0, 1) &&
                    nmb_render_draw(enc, 3, 0, 6, 1, 0) && nmb_encoder_memory_barrier(enc) && nmb_encoder_end(enc);
        enc = rb_ok ? nmb_compute_encoder_new(cb) : NULL;
        int cb_ok = enc && nmb_compute_set_pipeline(enc, pipeline) && nmb_encoder_set_buffer(enc, 0, input, 0, 0) &&
                    nmb_encoder_set_buffer(enc, 0, output, 0, 1) && nmb_encoder_set_bytes(enc, 0, &scale, sizeof scale, 2) &&
                    nmb_compute_dispatch(enc, grid, group, true) && nmb_encoder_memory_barrier(enc) && nmb_encoder_end(enc);
        CHECK(cb_ok && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0,
              "nmb_encoder_memory_barrier on render and compute encoders");
        nmb_command_buffer_release(cb);

        nmb_texture_release(yview);
        nmb_texture_release(stex);
        nmb_buffer_release(gsurf);
        nmb_texture_release(rtex);
        nmb_texture_release(ytex);
        nmb_buffer_release(yread);
        nmb_buffer_release(ysurf);
    }

    /* Apple's extended-range forms (rt patch 0012): a texture over a buffer keeps Apple's bytes there, decoded into its float
       image before the GPU reads it and encoded back after the GPU writes it; a GPU texture's CPU bytes are Apple's too. */
    {
        uint64_t xr = 0;
        CHECK(nmb_device_answer(device, "supportsExtendedXR10Formats", 0, &xr) && xr == 1, "supportsExtendedXR10Formats=1");
        /* BGR10_XR (554), 4x4, rows 16 bytes: red 1.0 (code 894), green 0.0 (384), blue -0.752941 (0), the top bits ones. */
        uint32_t words[16];
        for (int i = 0; i < 16; i++) words[i] = (894u << 20) | (384u << 10) | 0u | 0xC0000000u;
        NmbBuffer *xsurf = nmb_buffer_new(device, sizeof words, 0, words);
        struct NmbTextureDescriptor xtd;
        memset(&xtd, 0, sizeof xtd);
        xtd.type = 2; xtd.format = 554;
        xtd.width = 4; xtd.height = 4; xtd.depth = 1; xtd.levels = 1; xtd.samples = 1; xtd.array_length = 1;
        xtd.usage = 1 | 4; /* shader read, render target */
        NmbTexture *xtex = xsurf ? nmb_texture_new_on_buffer(xsurf, &xtd, 0, 16, true) : NULL;
        struct NmbTextureDescriptor xback;
        if (xtex) nmb_texture_describe(xtex, &xback);
        CHECK(xtex && xback.format == 554, "nmb_texture_new_on_buffer BGR10_XR (%s)", xtex ? "made" : nmb_last_error());
        NmbBuffer *xread = nmb_buffer_new(device, 4 * 4 * 8, 0, NULL);
        uint64_t xo[3] = {0, 0, 0}, xs[3] = {4, 4, 1};
        cb = nmb_command_buffer_new(queue);
        enc = nmb_blit_encoder_new(cb);
        int xok = xtex && xread && enc && nmb_blit_texture_to_buffer(enc, xtex, 0, 0, xo, xs, xread, 0, 32, 128, 0) &&
                  nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0;
        const uint16_t *xh = xread ? (const uint16_t *)nmb_buffer_contents(xread) : NULL;
        /* half 1.0 = 0x3c00, 0.0 = 0, -0.752941 = 0xba06; BGR10_XR reads alpha 1. */
        CHECK(xok && xh && xh[0] == 0x3c00 && xh[1] == 0 && xh[2] == 0xba06 && xh[3] == 0x3c00,
              "BGR10_XR decoded from Apple's bytes=(%#x,%#x,%#x,%#x)", xh ? xh[0] : 0, xh ? xh[1] : 0, xh ? xh[2] : 0, xh ? xh[3] : 0);
        nmb_command_buffer_release(cb);
        /* The GPU writes it (a copy into its image): red 0.0, green 1.0, blue 0.5 go back as codes 384, 894, 639. */
        uint16_t halves[16 * 4];
        for (int i = 0; i < 16; i++) { halves[i * 4] = 0; halves[i * 4 + 1] = 0x3c00; halves[i * 4 + 2] = 0x3800; halves[i * 4 + 3] = 0x3c00; }
        NmbBuffer *xsrc = nmb_buffer_new(device, sizeof halves, 0, halves);
        cb = nmb_command_buffer_new(queue);
        enc = nmb_blit_encoder_new(cb);
        int wok = xtex && xsrc && enc && nmb_blit_buffer_to_texture(enc, xsrc, 0, 32, 128, xs, xtex, 0, 0, xo, 0) &&
                  nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0;
        const uint32_t *xw = xsurf ? (const uint32_t *)nmb_buffer_contents(xsurf) : NULL;
        const uint32_t want = 639u | (894u << 10) | (384u << 20) | 0xC0000000u;
        CHECK(wok && xw && xw[0] == want && xw[15] == want, "BGR10_XR encoded back into Apple's bytes=%#x (want %#x)", xw ? xw[0] : 0, want);
        nmb_command_buffer_release(cb);
        /* A GPU texture of BGRA10_XR (552): Apple's 64-bit texels through replaceRegion and back through getBytes. */
        xtd.format = 552; xtd.usage = 1;
        NmbTexture *gtex = nmb_texture_new(device, &xtd);
        uint16_t texels[16 * 4], out[16 * 4];
        for (int i = 0; i < 16; i++) {
            texels[i * 4] = (uint16_t)((i * 61) % 1024) << 6;      /* blue */
            texels[i * 4 + 1] = (uint16_t)((i * 37 + 3) % 1024) << 6; /* green */
            texels[i * 4 + 2] = (uint16_t)(1023 - i) << 6;          /* red */
            texels[i * 4 + 3] = (uint16_t)(384 + i * 30) << 6;      /* alpha within [384, 894] */
        }
        uint64_t whole[6] = {0, 0, 0, 4, 4, 1};
        memset(out, 0, sizeof out);
        int rgok = gtex && nmb_texture_replace(gtex, whole, 0, 0, texels, 32, 128, sizeof texels) &&
                   nmb_texture_get_bytes(gtex, out, 32, 128, sizeof out, whole, 0, 0);
        CHECK(rgok && !memcmp(texels, out, sizeof out), "BGRA10_XR replaceRegion and getBytes in Apple's bytes (%s)",
              rgok ? "compared" : nmb_last_error());
        /* View of BGR10_XR (554) as BGR10_XR_sRGB (555): code 639 (sRGB 0.5) decodes to linear ~0.214 (half ~0x32db).
         * Read BOTH parent (linear 0.5 -> 0x3800) and sRGB view (~0.214 -> 0x32db) in the SAME command buffer to prove
         * rt patch 0017 re-decodes the shared image when conversion mode changes instead of aliasing by texture id. */
        uint32_t mid_words[16];
        for (int i = 0; i < 16; i++) mid_words[i] = (639u << 20) | (639u << 10) | 639u | 0xC0000000u;
        NmbBuffer *xmsurf = nmb_buffer_new(device, sizeof mid_words, 0, mid_words);
        NmbBuffer *xread_lin = nmb_buffer_new(device, 4 * 4 * 8, 0, NULL);
        xtd.format = 554; xtd.usage = 1 | 4;
        NmbTexture *xmtex = xmsurf ? nmb_texture_new_on_buffer(xmsurf, &xtd, 0, 16, true) : NULL;
        NmbTexture *xmview = xmtex ? nmb_texture_new_view(xmtex, 555 /* BGR10_XR_sRGB */, 2, levels, slices, true) : NULL;
        cb = nmb_command_buffer_new(queue);
        enc = nmb_blit_encoder_new(cb);
        int xvok = xmtex && xmview && xread_lin && xread && enc &&
                   nmb_blit_texture_to_buffer(enc, xmtex, 0, 0, xo, xs, xread_lin, 0, 32, 128, 0) &&
                   nmb_blit_texture_to_buffer(enc, xmview, 0, 0, xo, xs, xread, 0, 32, 128, 0) &&
                   nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0;
        const uint16_t *xlin = xread_lin ? (const uint16_t *)nmb_buffer_contents(xread_lin) : NULL;
        CHECK(xvok && xlin && xlin[0] >= 0x37f0 && xlin[0] <= 0x3810 &&
              xh && xh[0] >= 0x3200 && xh[0] <= 0x3380 && xh[1] == xh[0] && xh[2] == xh[0] && xh[3] == 0x3c00,
              "BGR10_XR + BGR10_XR_sRGB view in same CB: linear=%#x srgb=%#x",
              xlin ? xlin[0] : 0, xh ? xh[0] : 0);
        nmb_command_buffer_release(cb);
        nmb_buffer_release(xread_lin);
        nmb_texture_release(xmview);
        nmb_texture_release(xmtex);
        nmb_buffer_release(xmsurf);

        /* Two-plane RGB10A8_2P_XR10 (550, 'b3a8'): plane 0 colour words + plane 1 alpha bytes. */
        uint8_t b3a8[256];
        memset(b3a8, 0, sizeof b3a8);
        for (int y = 0; y < 4; y++) {
            uint32_t *row0 = (uint32_t *)(b3a8 + y * 16);
            for (int x = 0; x < 4; x++) row0[x] = (894u << 20) | (384u << 10) | 639u | 0xC0000000u; /* R=1, G=0, B=0.5 */
            memset(b3a8 + 64 + y * 16, 128, 4); /* A=~0.502 */
        }
        NmbBuffer *b3surf = nmb_buffer_new(device, sizeof b3a8, 0, b3a8);
        xtd.format = 550; xtd.usage = 1 | 4;
        NmbTexture *b3tex = b3surf ? nmb_texture_new_on_surface(b3surf, &xtd, 0, 16, 0x62336138u, 0, 4, 4, 64, 16) : NULL;
        cb = nmb_command_buffer_new(queue);
        enc = nmb_blit_encoder_new(cb);
        int b3ok = b3tex && xread && enc && nmb_blit_texture_to_buffer(enc, b3tex, 0, 0, xo, xs, xread, 0, 32, 128, 0) &&
                   nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0;
        CHECK(b3ok && xh && xh[0] == 0x3c00 && xh[1] == 0 && xh[2] == 0x3800 && xh[3] >= 0x37f0 && xh[3] <= 0x3820,
              "RGB10A8_2P_XR10 (b3a8) two-plane decode=(%#x,%#x,%#x,%#x)",
              xh ? xh[0] : 0, xh ? xh[1] : 0, xh ? xh[2] : 0, xh ? xh[3] : 0);
        nmb_command_buffer_release(cb);
        nmb_texture_release(b3tex);
        nmb_buffer_release(b3surf);

        /* 1D render target attachment (rt 0016: cameracaptured RenderPassKind::TextureType fix). */
        struct NmbTextureDescriptor t1d;
        memset(&t1d, 0, sizeof t1d);
        t1d.type = 0; /* Type1D */ t1d.format = 70; t1d.width = 8; t1d.height = 1; t1d.depth = 1; t1d.levels = 1; t1d.samples = 1; t1d.array_length = 1;
        t1d.usage = 1 | 4;
        NmbTexture *tex1d = nmb_texture_new(device, &t1d);
        struct NmbRenderPassDescriptor pass1d;
        memset(&pass1d, 0, sizeof pass1d);
        pass1d.colors[0].texture = tex1d;
        pass1d.colors[0].load = 2; pass1d.colors[0].store = 1;
        pass1d.colors[0].clear[0] = 1.0; pass1d.colors[0].clear[3] = 1.0;
        pass1d.width = 8; pass1d.height = 1; pass1d.array_length = 1; pass1d.samples = 1;
        cb = nmb_command_buffer_new(queue);
        enc = tex1d ? nmb_render_encoder_new(cb, &pass1d) : NULL;
        int ok1d = enc && nmb_encoder_end(enc) && nmb_command_buffer_commit(cb) && nmb_command_buffer_wait(cb, 10000) == 0;
        uint8_t row1d[8 * 4];
        uint64_t r1d[6] = {0, 0, 0, 8, 1, 1};
        ok1d = ok1d && nmb_texture_get_bytes(tex1d, row1d, 32, 32, sizeof row1d, r1d, 0, 0) &&
               row1d[0] == 255 && row1d[1] == 0 && row1d[2] == 0 && row1d[3] == 255;
        CHECK(ok1d, "1D render target pass clear + readback");
        /* 1D replaceRegion/getBytes with bytesPerRow == 0 (Metal 1D rule). */
        uint8_t in1d[8 * 4], out1d[8 * 4];
        for (size_t i = 0; i < sizeof in1d; i++) in1d[i] = (uint8_t)(0xa0 + i);
        memset(out1d, 0, sizeof out1d);
        int ok1d_zero = tex1d &&
                        nmb_texture_replace(tex1d, r1d, 0, 0, in1d, 0, 0, 0) &&
                        nmb_texture_get_bytes(tex1d, out1d, 0, 0, 0, r1d, 0, 0) &&
                        !memcmp(in1d, out1d, sizeof in1d);
        CHECK(ok1d_zero, "1D texture replaceRegion + getBytes with bytesPerRow=0");
        nmb_command_buffer_release(cb);
        nmb_texture_release(tex1d);

        /* MTLTextureDescriptor.swizzle forwarding: RenderBox uses {R,R,R,R} (masks/glyphs) and {R,G,B,1} (opaque icons). */
        const uint32_t sw_rrrr = 2u | (2u << 8) | (2u << 16) | (2u << 24); /* MTLTextureSwizzleRed = 2 */
        const uint32_t sw_rgb1 = 2u | (3u << 8) | (4u << 16) | (1u << 24); /* Red=2, Green=3, Blue=4, One=1 */
        struct NmbTextureDescriptor std_td = td;
        std_td.format = 10; /* R8Unorm */
        std_td.usage = 1;
        NmbTexture *sw_tex = nmb_texture_new_swizzle(device, &std_td, sw_rrrr);
        NmbBuffer *sw_buf = nmb_buffer_new(device, 8 * 64, 0, NULL);
        NmbTexture *sw_btex = sw_buf ? nmb_texture_new_on_buffer_swizzle(sw_buf, &std_td, 0, 64, false, sw_rgb1) : NULL;
        NmbTexture *sw_htex = heap ? nmb_heap_new_texture_swizzle(heap, &std_td, UINT64_MAX, sw_rrrr) : NULL;
        CHECK(sw_tex && nmb_texture_resource_id(sw_tex) != 0 && sw_btex && sw_htex,
              "nmb_texture_new*_swizzle ({R,R,R,R} and {R,G,B,1})");
        nmb_texture_release(sw_htex);
        nmb_texture_release(sw_btex);
        nmb_buffer_release(sw_buf);
        nmb_texture_release(sw_tex);

        /* Block-compressed 4x4 texture (180x180 = 45x45 blocks = 32,400 bytes, exact block-row length, no 4x OOB). */
        struct NmbTextureDescriptor btd = td;
        btd.format = 152; /* BC7_RGBAUnorm (4x4, 16 B/block; universally supported on ANV and Turnip) */
        btd.width = 180; btd.height = 180; btd.usage = 1;
        NmbTexture *btex = nmb_texture_new(device, &btd);
        if (btex) {
            const uint64_t row = 45 * 16; /* 720 bytes/block-row */
            const uint64_t exact_len = row * 45; /* 32,400 bytes (NOT 720 * 180 = 129,600) */
            uint8_t *blocks = calloc(1, exact_len);
            uint8_t *blocks_back = calloc(1, exact_len);
            for (size_t i = 0; i < exact_len; i++) blocks[i] = (uint8_t)((i * 13) & 0xff);
            uint64_t br[6] = {0, 0, 0, 180, 180, 1};
            int bok = blocks && blocks_back &&
                      nmb_texture_replace(btex, br, 0, 0, blocks, row, exact_len, exact_len) &&
                      nmb_texture_get_bytes(btex, blocks_back, row, exact_len, exact_len, br, 0, 0) &&
                      !memcmp(blocks, blocks_back, exact_len);
            CHECK(bok, "4x4 block-compressed 180x180 replaceRegion + getBytes with exact %llu-byte block-row buffer",
                  (unsigned long long)exact_len);
            free(blocks_back);
            free(blocks);
            nmb_texture_release(btex);
        }

        /* Dynamic vertex stride (MTLBufferLayoutStrideDynamic = UINT64_MAX -> None, not truncated to u32::MAX). */
        struct NmbRenderPipelineDescriptor drd = rd;
        drd.vertex_inputs = 1;
        drd.attributes[0].format = 29; /* Float2 */
        drd.attributes[0].offset = 0;
        drd.attributes[0].buffer = 0;
        drd.layouts[0].stride = UINT64_MAX;
        drd.layouts[0].step_function = 1; /* PerVertex */
        drd.layouts[0].step_rate = 1;
        NmbRenderPipeline *drp = nmb_render_pipeline_new(device, &drd);
        CHECK(drp != NULL, "nmb_render_pipeline_new with MTLBufferLayoutStrideDynamic (UINT64_MAX)");
        nmb_render_pipeline_release(drp);

        nmb_texture_release(gtex);
        nmb_buffer_release(xsrc);
        nmb_buffer_release(xread);
        nmb_texture_release(xtex);
        nmb_buffer_release(xsurf);
    }

    /* The work census's clock words (rt 0060, the GP row's ck): the calls of the runtime's host clock and the readings
     * of the system's clock they made, one a call here (the counter serves only on an AArch64 CPU with
     * METAL2VULKAN_HOST_TIME_COUNTER=1, where the readings are one a second). */
    extern size_t m2v_work_census(uint64_t *out, size_t count);
    uint64_t work[97];
    memset(work, 0, sizeof work);
    CHECK(m2v_work_census(work, 80) == 80 && m2v_work_census(work, 97) == 97 && work[31] > 0 && work[32] > 0 &&
              work[32] <= work[31],
          "m2v_work_census's clock words (%llu calls, %llu readings)", (unsigned long long)work[31],
          (unsigned long long)work[32]);
    /* rt 0062's words (the GD row): every submission of a queue counted once by the submissions in flight as it went,
     * no queue yielding here (METAL2VULKAN_QUEUE_YIELD_MS unset), and the process's queues with the one a
     * setGPUPriority: of 2 or more lowers, until it asks 1 again. */
    extern void nmb_queue_set_gpu_priority(NmbQueue *, uint32_t priority, uint32_t background);
    uint64_t went = work[33] + work[34] + work[35] + work[36] + work[37];
    CHECK(went > 0 && work[39] <= went && work[41] == 0 && work[43] >= 1 && work[44] == 0 && work[45] == 0 &&
              work[46] == 0 && work[47] == 0,
          "m2v_work_census's depth words (%llu submissions, %llu queues, %llu lowered)", (unsigned long long)went,
          (unsigned long long)work[43], (unsigned long long)work[44]);
    /* rt 0066's words (the GN row): every submission counted once by where it would go with a second, lower queue: the
     * low ones, the kept ones and the not plain ones are bulk queues' and no more than them, and a wait for the low
     * lane is a first-lane submission's. */
    CHECK(work[48] == went && work[50] <= work[48] && work[52] + work[54] + work[55] == work[50] &&
              work[60] <= work[48] - work[52] && work[61] <= work[60] && work[62] <= work[52] && work[53] <= work[51] &&
              work[51] <= work[49],
          "m2v_work_census's lane words (%llu submissions, %llu bulk, %llu low, %llu kept, %llu not plain, %llu cross)",
          (unsigned long long)work[48], (unsigned long long)work[50], (unsigned long long)work[52],
          (unsigned long long)work[54], (unsigned long long)work[55], (unsigned long long)work[60]);
    /* rt 0067's words (the GU row): with a second, higher queue instead, the fast ones, the kept ones and the not plain
     * ones are the queues' that are not bulk, each once, and a wait for the fast lane is a first-lane submission's. */
    CHECK(work[64] + work[67] + work[69] == work[48] - work[50] && work[66] <= work[64] &&
              work[75] <= work[48] - work[64] && work[71] <= work[69] && work[72] <= work[69] && work[73] <= work[69] &&
              work[74] <= work[69] && work[76] + work[77] + work[78] + work[79] == 0,
          "m2v_work_census's fast-lane words (%llu short: %llu fast, %llu kept, %llu not plain; %llu cross)",
          (unsigned long long)(work[48] - work[50]), (unsigned long long)work[64], (unsigned long long)work[67],
          (unsigned long long)work[69], (unsigned long long)work[75]);
    /* rt 0068's words (the GX rows): with METAL2VULKAN_FAST_LANE unset the lane's state is 0; asked for (=1), it is 1
     * where the driver gives one queue (lavapipe) and 2 where the lane is made. Nothing goes by a lane not made. */
    {
        const char *fl = getenv("METAL2VULKAN_FAST_LANE");
        const int asked = fl && !strcmp(fl, "1");
        uint64_t lane = 0;
        for (int i = 80; i < 96; i++) lane += work[i];
        CHECK(asked ? (work[96] == 2 || (work[96] == 1 && lane == 0)) : (lane == 0 && work[96] == 0),
              "m2v_work_census's fast-lane placements %s (%llu, state %llu)",
              asked ? "with the lane asked for" : "with no lane",
              (unsigned long long)lane, (unsigned long long)work[96]);
    }
    nmb_queue_set_gpu_priority(queue, 4, 0);
    nmb_queue_set_gpu_priority(queue, 2, 1);
    CHECK(m2v_work_census(work, 64) == 64 && work[44] == 1, "a queue asked priority 4 is lowered (%llu)",
          (unsigned long long)work[44]);
    nmb_queue_set_gpu_priority(queue, 1, 0);
    CHECK(m2v_work_census(work, 64) == 64 && work[44] == 0, "and at priority 1 no longer (%llu)",
          (unsigned long long)work[44]);
    /* The GPU memory row's census (CommandPoolRow.inc's GM and RP lines), weak in the plug-in. */
    uint64_t census[16];
    CHECK(m2v_memory_census(census, 16) == 16 && census[1] > 0 && census[12] >= 1 && census[13] >= census[12],
          "m2v_memory_census (allocations %llu MiB, placed %llu MiB, render encoders %llu, passes %llu)", (unsigned long long)(census[1] >> 20),
          (unsigned long long)(census[2] >> 20), (unsigned long long)census[12], (unsigned long long)census[13]);
    /* Counts the plug-in's telemetry rows read. */
    uint64_t mem[10];
    CHECK(nmb_device_memory_counts(device, mem) && mem[0] > 0, "nmb_device_memory_counts (allocated %llu, placed %llu)", (unsigned long long)mem[0],
          (unsigned long long)mem[1]);

    nmb_fence_release(fence);
    nmb_event_release(event);
    nmb_argument_encoder_release(ae);
    nmb_buffer_release(ab);
    nmb_depth_stencil_release(ds);
    nmb_sampler_release(sampler);
    nmb_texture_release(ht);
    nmb_buffer_release(hb);
    nmb_heap_release(heap);
    {
        /* A heap's memory (the GH row's heap bytes, m2v_memory_kinds word 1). With METAL2VULKAN_LAZY_HEAPS=1 a heap
           holds none before its first placement and none again once its last resource went and a trim ran, and a
           placement after that takes its block again; otherwise its size from its making to its release. */
        extern size_t m2v_memory_kinds(uint64_t *out, size_t count);
        const char *lz = getenv("METAL2VULKAN_LAZY_HEAPS");
        int lazy = lz && !strcmp(lz, "1");
        uint64_t k[16], held[5];
        const uint64_t hsize = 8 << 20;
        memset(k, 0, sizeof k); m2v_memory_kinds(k, 16); held[0] = k[1];
        NmbHeap *lh = nmb_heap_new(device, 0, hsize, 2 << 4 /* private */);
        memset(k, 0, sizeof k); m2v_memory_kinds(k, 16); held[1] = k[1];
        NmbBuffer *lb = lh ? nmb_heap_new_buffer(lh, 4096, 2 << 4, UINT64_MAX) : NULL;
        memset(k, 0, sizeof k); m2v_memory_kinds(k, 16); held[2] = k[1];
        if (lb) nmb_buffer_release(lb);
        nmb_device_trim_memory(device, 0);
        memset(k, 0, sizeof k); m2v_memory_kinds(k, 16); held[3] = k[1];
        NmbTexture *lt = lh ? nmb_heap_new_texture(lh, &td, UINT64_MAX) : NULL;
        memset(k, 0, sizeof k); m2v_memory_kinds(k, 16); held[4] = k[1];
        uint64_t empty = lazy ? held[0] : held[0] + hsize;
        CHECK(lh && lb && lt && nmb_heap_size(lh) == hsize && held[1] == empty && held[2] == held[0] + hsize &&
                  held[3] == empty && held[4] == held[0] + hsize,
              "a heap's memory, lazy %d: %llu at its making, %llu with a buffer, %llu after it went and a trim, %llu with a texture (others %llu)",
              lazy, (unsigned long long)held[1], (unsigned long long)held[2], (unsigned long long)held[3],
              (unsigned long long)held[4], (unsigned long long)held[0]);
        if (lt) nmb_texture_release(lt);
        if (lh) nmb_heap_release(lh);
        /* The biggest heap's kind, live resources and reach (the GH top row, m2v_memory_kinds words 12 to 14): a
           placement heap of 64 MiB with one buffer of 4096 bytes at 16 MiB. A reader that passes 12 gets 12. */
        NmbHeap *ph = nmb_heap_new(device, 1, 64 << 20, 2 << 4 /* private */);
        NmbBuffer *phb = ph ? nmb_heap_new_buffer(ph, 4096, 2 << 4, 16 << 20) : NULL;
        memset(k, 0, sizeof k);
        size_t kn = m2v_memory_kinds(k, 16);
        uint64_t k12[12];
        CHECK(ph && phb && kn == 16 && k[3] == (64 << 20) && k[12] == 1 && k[13] == 1 && k[14] == (16 << 20) + 4096 &&
                  m2v_memory_kinds(k12, 12) == 12,
              "the biggest heap's kind, resources and reach (%zu words: %llu bytes, placement %llu, %llu live, reach %llu)",
              kn, (unsigned long long)k[3], (unsigned long long)k[12], (unsigned long long)k[13],
              (unsigned long long)k[14]);
        if (phb) nmb_buffer_release(phb);
        if (ph) nmb_heap_release(ph);
    }
    nmb_texture_release(view);
    nmb_buffer_release(pb);
    nmb_buffer_release(colb);
    nmb_texture_release(target);
    nmb_reflection_release(reflection);
    nmb_render_pipeline_release(rp);
    nmb_function_release(vf);
    nmb_function_release(ff);
    nmb_compute_pipeline_release(pipeline);
    nmb_function_release(kernel);
    nmb_library_release(library);
    nmb_buffer_release(input);
    nmb_buffer_release(output);
    nmb_buffer_release(nocopy);
    nmb_buffer_release(small);
    nmb_buffer_release(large);
    nmb_buffer_release(with);
    nmb_queue_release(queue);
    nmb_device_release(device);
    CHECK(was_released == 1, "the no-copy buffer's deallocator ran once its import was freed");
    printf("%d failed\n", failures);
    return failures;
}
