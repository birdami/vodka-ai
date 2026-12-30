# Smooth lamp shadows

`b1eb5db361c10621.compute.hlsl` is the filter that **Smooth lamp shadows** uses for ray-traced lamp shadows. With the setting off, the file of the same name in `shaders/replace` runs instead.

`crates/larp-gpu/build/shaders.rs` compiles it and builds it into the program, so the shader folder of a release stays as it is. After a change, update the length of the source in the tests of `crates/larp-gpu/src/shader_replace.rs`.
