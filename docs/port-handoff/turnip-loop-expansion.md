# Turnip indirect shader loops

[Issue #314](https://github.com/akshaynexus/OneiOS/issues/314) reports a Galaxy
S25 Ultra session on 0.1.90. Guest memory shedding began before the GPU
host received signal 9. A busy graphics thread was sampled in `mmap`. The
return log also records an earlier GPU host reclaimed by the kernel. The
session log contains neither the offending shader nor per-compile allocation
counts. It cannot identify the allocation that prompted the kill.

## Compiler fix

The [Mesa overlay](../../runtime/ikernel-gpuhost/patches/mesa/0008-bound-ir3-indirect-loop-expansion.patch)
fixes a reproducible source of memory growth in the native Turnip build.
In Mesa's NIR optimizer, indexing a local array with a loop counter can set
`force_unroll`. The previous hint check in overlay 0006 rejected expensive
expansions, but this second path still cloned the entire body up to 32
times. An earlier pass may already have expanded an inner loop.

Gen6 and newer IR3 targets now apply the existing 2,048 estimated instruction
cost budget to this optimization too. The compiler can keep the loop and
lower dynamically indexed locals to registers or scratch. Small loops still
unroll. The default zero budget retains the earlier behavior for other
targets, including those requiring indirect lowering. There is no change to
compile worker counts, GPU clocks or thermal policy.

## Host verification

Both 32-trip tests with 128 integer multiplies expanded to 4,096 multiplies
before the fix, with or without a SPIR-V unroll hint. Both now retain 128.
The smaller 32-multiply body still expands to 1,024 and the zero-budget
control still expands 128 to 4,096. The pinned NIR suite passed 6,175 tests
with 10 disabled.

In a separate synthetic stress run, the unhinted fixture used 32,768
multiplies. With the zero budget the pass emitted 1,048,576 multiplies.
With the IR3 budget it kept 32,768. The respective Linux test processes
peaked at 343,296 and 25,776 KiB (`getrusage`, `ru_maxrss`). This measures
one compiler pass on the host. The memory cost of a particular phone
shader still depends on its contents and earlier optimizations.

The Android arm64 driver built successfully and exported the same symbol
as 0.1.90. All ten GPU builder tests passed. To reproduce the four
regressions using the prepared Mesa sources and Mesa's own host tests,
run from the repository root with a fresh output directory.

```sh
oneios-tool build ikernel gpu --gpu-parts driver
scratch=$(mktemp -d)
mkdir "$scratch/mesa"
git -C out/ikernel-cache/gpu/src/mesa archive HEAD | tar -x -C "$scratch/mesa"
meson setup "$scratch/native" "$scratch/mesa" -Dbuildtype=plain -Dbuild-tests=true \
  -Dgallium-drivers= -Dvulkan-drivers=freedreno -Dfreedreno-kmds=msm \
  -Dglx=disabled -Degl=disabled -Dplatforms= -Dllvm=disabled -Dopengl=false \
  -Dgles1=disabled -Dgles2=disabled -Dvideo-codecs= -Dc_args=-O1 -Dcpp_args=-O1
ninja -C "$scratch/native" src/compiler/nir/nir_tests
"$scratch/native/src/compiler/nir/nir_tests" --gtest_filter='nir_loop_unroll_test.*indirect*'
```

## Phone verification

The combined driver and Reims changes were booted on a
[Galaxy S24 Ultra](s26-compile.md). The reporting Galaxy S25 Ultra still
needs a matching run. Stage the updated runtime
with `lib/libvulkan_freedreno.so` from `out/ikernel/gpu/driver/`. A prebuilt
`TURNIP` override must itself contain the fix. Repeat the same activity
past 88 seconds and compare GPU host RSS, memory shedding, successful
framebuffer presents and the return to One UI. Check for rendering changes
in complex shaders. A session with fewer unrolled instructions could
use more dynamic indexing at draw time. To isolate that trade-off,
rebuild the driver with the overlay series ending at 0007 while keeping
the rest of the runtime identical.
