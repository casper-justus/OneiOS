// SPDX-License-Identifier: MIT
//! A library's census on a device: every kernel made into a compute pipeline state, and every
//! vertex function with its library's own fragment (`<name>_vert_<x>` with `<name>_frag_<x>`, or
//! `_vert` with `_frag`) made into a render pipeline state of one BGRA8Unorm attachment, through
//! the runtime, so the driver compiles each. The plug-in's self-test runs it over QuartzCore's
//! library (nmb_selftest's qc_ counts); `m2v-rt-check --census` over any metallibs on the laptop.
//!
//! Each function's `functionConstantsDictionary` is read first, as a client that specializes reads it (CMCapture's SoftISP
//! checks every constant's type and index before it gives a value): a refusal is a failure. A function that declares
//! constants is made specialized with each of them zero (false for a bool), as the plug-in's zero-rest retry makes it: Metal
//! makes no pipeline of an unspecialized function that declares one.
//!
//! With a threadgroup size (`m2v-rt-check --census-threads WxHxD`), each kernel's state is also asked for the pipeline a
//! dispatch of one threadgroup of that size runs (`ComputePipelineState::prepare_dispatch`), as a client that dispatches
//! that size makes it: the driver compiles the kernel at that workgroup size (an observing kernel's `LocalSize`), so a
//! kernel the driver cannot run there (ir3's barrier rule on the Adreno 830, docs/gpu.md zm73) is a failure.

use metal2vulkan::library::FunctionStage;
use metal2vulkan_runtime as rt;
use std::time::{Duration, Instant};

#[derive(Default, Debug)]
pub struct Census {
    pub functions: u32,
    pub kernels_ok: u32,
    pub kernels_failed: u32,
    pub pairs_ok: u32,
    pub pairs_failed: u32,
    /// Functions whose `functionConstantsDictionary` names one constant or more (made specialized, every constant zero).
    pub with_constants: u32,
    /// Functions whose `functionConstantsDictionary` the runtime refused (each listed in `failures`).
    pub dictionaries_failed: u32,
    /// Tile functions, not made: a tile pipeline needs its pass's attachments.
    pub tiles: u32,
    /// With a threadgroup size: kernels whose pipeline at that size was made, those whose pipeline the driver refused,
    /// and those whose dispatch at that size makes no pipeline of its own (rt refuses it, or it records nothing).
    pub sized_ok: u32,
    pub sized_failed: u32,
    pub sized_none: u32,
    /// Wall time of the makes (translation, lowering and the driver's compile).
    pub time: Duration,
    /// Each failure: the function (or pair) and the runtime's reason, first line.
    pub failures: Vec<(String, String)>,
}

fn first_line(e: impl std::fmt::Display) -> String {
    let text = format!("{e}");
    text.lines().next().unwrap_or("").chars().take(240).collect()
}

/// The stage descriptor of `function`: specialized with every constant it declares zero when its dictionary names any.
fn described(function: metal2vulkan::library::Function, constants: bool) -> Result<rt::FunctionDescriptor, String> {
    let mut values = metal2vulkan::library::FunctionConstantValues::defaults();
    if constants {
        crate::abi::shader::zero_rest(&function, &mut values)?;
    }
    let mut descriptor = rt::FunctionDescriptor::new(function);
    if constants {
        descriptor.constants = values;
        descriptor.specialized = true;
    }
    Ok(descriptor)
}

/// The census of the metallib (or AIR) `bytes` on `device`; with `threads`, each kernel's pipeline at that threadgroup
/// size too.
pub fn census(
    device: &rt::Device,
    indices: &crate::indices::Indices,
    bytes: &[u8],
    threads: Option<[u32; 3]>,
) -> Result<Census, String> {
    let library = rt::Library::parse(bytes).map_err(|e| format!("library: {}", first_line(e)))?;
    let mut out = Census::default();
    let start = Instant::now();
    let mut vertices = Vec::new();
    let mut fragments = Vec::new();
    let infos: Vec<(String, FunctionStage)> = library.functions().map(|f| (f.name.to_string(), f.stage)).collect();
    out.functions = infos.len() as u32;
    // Each function's functionConstantsDictionary: whether it declares constants (made specialized), or a refusal.
    let mut constants = std::collections::BTreeMap::new();
    for (name, _) in &infos {
        let dictionary = library
            .function(name)
            .map_err(first_line)
            .and_then(|f| f.function_constants_dictionary().map_err(first_line));
        match dictionary {
            Ok(dictionary) => {
                out.with_constants += u32::from(!dictionary.is_empty());
                constants.insert(name.clone(), !dictionary.is_empty());
            }
            Err(why) => {
                out.dictionaries_failed += 1;
                out.failures.push((name.clone(), format!("functionConstantsDictionary: {why}")));
            }
        }
    }
    let declares = |name: &str| constants.get(name).copied().unwrap_or(false);
    for (name, stage) in infos {
        match stage {
            FunctionStage::Kernel => {
                let made = library.function(&name).map_err(|e| first_line(e)).and_then(|function| {
                    let descriptor = rt::ComputePipelineDescriptor::new(rt::StageSource::Function(described(
                        function,
                        declares(&name),
                    )?));
                    device.new_compute_pipeline_state(&descriptor, |s| indices.sampler_ids(s)).map_err(first_line)
                });
                match made {
                    Ok(state) => {
                        out.kernels_ok += 1;
                        if let Some(size) = threads {
                            match sized(&state, size) {
                                None => out.sized_none += 1,
                                Some(refused) if refused.is_empty() => out.sized_ok += 1,
                                Some(refused) => {
                                    out.sized_failed += 1;
                                    let [x, y, z] = size;
                                    let which = refused.join(" and ");
                                    out.failures.push((
                                        name,
                                        format!(
                                            "its {which} pipeline at {x}x{y}x{z} was not made (the driver refused it)"
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                    Err(why) if why.contains("TileAttachments") => out.tiles += 1,
                    Err(why) => {
                        out.kernels_failed += 1;
                        out.failures.push((name, why));
                    }
                }
            }
            FunctionStage::Vertex => vertices.push(name),
            FunctionStage::Fragment => fragments.push(name),
            _ => {}
        }
    }
    for vname in &vertices {
        let Some(fname) = [vname.replace("_vert_", "_frag_"), vname.replacen("_vert", "_frag", 1)]
            .into_iter()
            .find(|candidate| fragments.iter().any(|n| n == candidate))
        else {
            continue;
        };
        let made = (|| -> Result<(), String> {
            let v = library.function(vname).map_err(first_line)?;
            let f = library.function(&fname).map_err(first_line)?;
            let mut descriptor =
                rt::RenderPipelineDescriptor::new(rt::StageSource::Function(described(v, declares(vname))?));
            descriptor.fragment = Some(rt::StageSource::Function(described(f, declares(&fname))?));
            descriptor.color_attachments[0] = Some(rt::ColorAttachmentDescriptor::new(rt::PixelFormat::BGRA8Unorm));
            device.new_render_pipeline_state(&descriptor, |s| indices.sampler_ids(s)).map(|_| ()).map_err(first_line)
        })();
        match made {
            Ok(()) => out.pairs_ok += 1,
            Err(why) => {
                out.pairs_failed += 1;
                out.failures.push((format!("{vname}+{fname}"), why));
            }
        }
    }
    out.time = start.elapsed();
    Ok(out)
}

/// The pipelines of `size` a dispatch can run that were not made once asked for: a whole threadgroup's (`Threadgroups`)
/// and a partial one's (`Threads` one short of `size` in x, the partial-threadgroups variant an observing kernel lowers
/// apart, with its emulated SIMD groups where it has them). None where neither dispatch makes a pipeline of its own.
fn sized(state: &rt::ComputePipelineState, size: [u32; 3]) -> Option<Vec<&'static str>> {
    let partial = [size[0].saturating_sub(1).max(1), size[1], size[2]];
    let dispatches = [("whole", rt::Dispatch::Threadgroups([1; 3])), ("partial", rt::Dispatch::Threads(partial))];
    let mut any = false;
    let mut refused = Vec::new();
    // A state's main pipeline reads unmade until it is finished; a dispatch of its size runs that pipeline.
    let _ = state.finish_pipeline();
    for (kind, dispatch) in dispatches {
        if state.dispatch_variant(dispatch, size, &[], [1, 1]).is_none() {
            continue;
        }
        // prepare_dispatch reports only a stage-bound refusal (a kernel whose `[[stage_in]]` the consumer's helper fills
        // first, not made here); a make the driver failed leaves the variant unmade.
        if state.prepare_dispatch(dispatch, size, &[], [1, 1]).is_err() {
            continue;
        }
        any = true;
        if state.dispatch_variant(dispatch, size, &[], [1, 1]).is_some_and(|(_, made)| !made) {
            refused.push(kind);
        }
    }
    any.then_some(refused)
}

/// One vertex/fragment pair of the library `bytes`, made with each color format of `formats` as
/// its only attachment (index 0): the runtime's whole answer for each (not cut to a line), so a
/// refusal a client's crash report truncates (`... at metada`) is read whole. A pair from two
/// different shader families (QuartzCore's `downsample_blur_vert_lph` with `alpha_threshold_lph`,
/// issue #81) is one the name-matched census never makes. `as_bridge`: each format as the plug-in holds it
/// (`abi::stored`: Apple's extended-range and padded forms in formats rt renders), else as rt is asked.
pub fn pair(
    device: &rt::Device,
    indices: &crate::indices::Indices,
    bytes: &[u8],
    vertex: &str,
    fragment: &str,
    formats: &[rt::PixelFormat],
    as_bridge: bool,
) -> Result<Vec<(rt::PixelFormat, &'static str, Result<(), String>)>, String> {
    use metal2vulkan::metal::{BlendFactor, ColorWriteMask};
    let library = rt::Library::parse(bytes).map_err(|e| format!("library: {}", first_line(e)))?;
    let mut out = Vec::new();
    // Each format plain, with the premultiplied "over" blend Core Animation draws layers with, and with a mask of
    // alpha alone and of the colour alone (the refusals of a blend or a mask differ by format: A8Unorm's alpha in red,
    // the extended-range forms).
    let variants: [(&'static str, bool, ColorWriteMask); 4] = [
        ("plain", false, ColorWriteMask::ALL),
        ("over", true, ColorWriteMask::ALL),
        ("mask-a", false, ColorWriteMask::ALPHA),
        ("mask-rgb", false, ColorWriteMask::RED | ColorWriteMask::GREEN | ColorWriteMask::BLUE),
    ];
    for &format in formats {
        for &(variant, blend, mask) in &variants {
            let made = (|| -> Result<(), String> {
                let v = library.function(vertex).map_err(|e| format!("{e}"))?;
                let f = library.function(fragment).map_err(|e| format!("{e}"))?;
                let layout = stage_in_layout(&v)?;
                let mut descriptor =
                    rt::RenderPipelineDescriptor::new(rt::StageSource::Function(rt::FunctionDescriptor::new(v)));
                descriptor.vertex_descriptor = layout;
                descriptor.fragment = Some(rt::StageSource::Function(rt::FunctionDescriptor::new(f)));
                // as the plug-in holds it (`abi::stored`), unless the runtime's own answer is asked for
                let held = if as_bridge { crate::abi::stored(format) } else { format };
                let mut color = rt::ColorAttachmentDescriptor::new(held);
                color.write_mask = mask;
                if blend {
                    color.blending_enabled = true;
                    color.destination_rgb_blend_factor = BlendFactor::OneMinusSourceAlpha;
                    color.destination_alpha_blend_factor = BlendFactor::OneMinusSourceAlpha;
                }
                descriptor.color_attachments[0] = Some(color);
                device
                    .new_render_pipeline_state(&descriptor, |s| indices.sampler_ids(s))
                    .map(|_| ())
                    .map_err(|e| format!("{e}"))
            })();
            out.push((format, variant, made));
        }
    }
    Ok(out)
}

/// The vertex descriptor a client gives a `[[stage_in]]` vertex function: each of its attributes
/// at the vertex format of its own type, packed one after another in buffer 30 (a buffer index
/// QuartzCore's functions bind nothing at). None for a function without attributes.
fn stage_in_layout(function: &metal2vulkan::library::Function) -> Result<Option<rt::VertexDescriptor>, String> {
    use metal2vulkan::metal::VertexFormat;
    use metal2vulkan::pipeline::{VertexAttributeDescriptor, VertexBufferLayoutDescriptor};
    const BUFFER: u32 = 30;
    let properties = function.properties(&metal2vulkan::Budget::standard()).map_err(|e| format!("properties: {e}"))?;
    let Some(attributes) = properties.vertex_attributes() else { return Ok(None) };
    let mut descriptor = rt::VertexDescriptor::new();
    let mut offset = 0u32;
    for a in attributes {
        let ty = a.attribute_type().name().trim_start_matches("MTLDataType");
        let format = VertexFormat::from_name(&format!("MTLVertexFormat{ty}"))
            .ok_or_else(|| format!("attribute {} ({}): no vertex format for {ty}", a.attribute_index(), a.name()))?;
        // 4 bytes a lane, at most 4 lanes: enough room for every float, half, int and short type
        let lanes = ty.chars().last().and_then(|c| c.to_digit(10)).unwrap_or(1);
        descriptor.attributes.insert(a.attribute_index(), VertexAttributeDescriptor::new(format, offset, BUFFER));
        offset += 4 * lanes;
    }
    descriptor.layouts.insert(BUFFER, VertexBufferLayoutDescriptor::new(Some(offset.max(4))));
    Ok(Some(descriptor))
}
