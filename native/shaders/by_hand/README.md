# Programs by hand

Compute and mesh programs that run in the place of the pack's own on Radeon RX 9000 and NVIDIA cards. They are compiled with the renderer
and are part of the program (`render/by_hand.rs`); the pack is not changed, so nobody's has to be made again. Each runs only where the pack binds what it
was written for. `LARP_NATIVE_BY_HAND=0` turns them off, `=1` tries them on another card. A program that asks for waves of a width
the card does not have is left out, and if the driver refuses one, the pack's own runs. They are compiled ahead of play like all others.

Nearly all of the work written by hand is that of **recompdev/Tequila** (`shaders/native`, commit 2f7e0130, GPL-3.0). Changed here:

* the registers, so that they are the ones of the pack this translator makes;
* mesh programs: the word of the byte shifts is one place earlier on AMD packs (no zero word before it); for NVIDIA packs (`USER_ZERO` at word 17 before `RAW_SHIFTS` at word 18), `build.rs` also compiles `-D LARP_USER_ZERO=1` `.z.dxil` variants for `792314eae4f7da77` and `ea2eadde55090b27` (indexing `b0` dynamically through `USER_ZERO` and emitting counted `SetMeshOutputCounts(nv, np)`), while `4ee6e34d8e008c63` and `b7a81f5b96f4ca93` stay on the pack version on NVIDIA for now;
* mesh programs in `mesh`: 128 vertices and 128 triangles are announced at once, and what is not used shows nothing. Counting first was slower on
  RDNA 4. `mesh_counted` holds what is faster as its authors have it.
* whole-number textures are read as such, and what our pack does not bind is reached through the title's own table of views;
* what the title rounds to half is rounded to the nearest, not cut (`71883e40620a567a`, 52 places), and sums are added in the title's order where that
  brought the results closer (`34fb51b8a0312e82`, `940c2635dc1312f4`, `f0c91b4d2578f5bf`).

## How they are built

`crates/hustler-pc/build.rs` compiles all 22 from the sources in this folder (plus 2 `-D LARP_USER_ZERO=1` mesh variants); `render/by_hand.rs` keeps separate Radeon (20) and NVIDIA (20) lists so changes to one card do not affect warm-up or play on the other. No finished
program of theirs is kept in the repository, and none is made from the pack. `191ecaed66eea3b1`, `2561af9577c47289`, `2dc364df5d3278b8`, `b8f3f7979d6bbc50`, and `eae3498e6553afa8` are ports of `shaders/replace/<hash>.compute.hlsl` of this repository with the
registers of the pack (`191ecaed66eea3b1` and `b8f3f7979d6bbc50` keep the console's 8-bit tile packing used by the pack), and `ab5455fc6abb804f` is a Wave32 rewrite made for this repository. It and `2561af9577c47289` run on NVIDIA alone, where they were timed.

`LARP_PC_RENDER_SWAP=<folder>` tries a changed one without a build. When the translator binds a program otherwise, its registers have to be compared again and its
mark in `by_hand.rs` renewed (`they_all_fit_the_pack` says which).

Times are of one RX 9060 XT without the title unless noted otherwise, on kept passes and draws of real frames: a dispatch, or one of 256 draws. "Apart" is how
far the results are from the pack's program over all kept passes; buffers that differ by themselves when the pack's program runs twice are left out
of it. These passes are 1712x960 (FSR Quality at 1440p); 2560x1440 is below the table.

| program | what it does | pack | here | apart |
| --- | --- | --- | --- | --- |
| `34fb51b8a0312e82` | diffuse and specular light over time | 0.282 ms | 0.215 ms | 12 passes, 75873 words, nearly all by the last step; 170 by more than 4 % |
| `71883e40620a567a` | reflections over time | 0.221 ms | 0.072 ms | 12 passes, 350 words, none by more than 4 % |
| `940c2635dc1312f4` | the final gather, translucent tiles | 0.263 ms | 0.166 ms | 12 passes, 1861 words, 20 by more than 4 % |
| `8cb27ccf2d50c606` | radiance of the probes, a tile at a time | 0.218 ms | 0.108 ms | 12 passes, 10 words |
| `f0c91b4d2578f5bf` | material masks: normal, roughness, layer | 0.147 ms | 0.103 ms | 3 passes; the normal at 3 % of the points, at 0.1 % by more than 4 % |
| `488b12f581b37bfc` | the material mask of the last frame | 0.103 ms | 0.089 ms | 3 passes, 72 words |
| `84cab312955c0693` | two grids of samples weighted by brightness | 0.070 ms | 0.050 ms | 3 passes, none |
| `2f03a2df10503cef` | depth hierarchy, tile kinds | 0.052 ms | 0.051 ms | 3 passes, none |
| `2da4beb386509b77` | six smaller pictures weighted by colour | 0.038 ms | 0.035 ms | 3 passes, none |
| `bad01f53f53248e5` | sorts 16x16 tiles by depth | 0.038 ms | 0.035 ms | 3 passes, none |
| `93cbd0fbe56c13e3` | the smaller picture weighted by brightness | 0.036 ms | 0.032 ms | 3 passes, none |
| `8f9eb68d0c6dd5cf` | skinning | 0.008 ms | 0.008 ms (-5 %) | 3 passes, none |
| `b7a81f5b96f4ca93` | mesh, 9 groups | 0.292 us | 0.271 us | positions none, the rest at most 0.06 % |
| `ea2eadde55090b27` | mesh, 14 and 25 groups | 0.567, 0.961 us | 0.448, 0.750 us | positions none, the rest at most 0.008 % |
| `4ee6e34d8e008c63` | mesh, 3 groups | 0.570 us | 0.487 us | positions none, the rest at most 0.00003 % |
| `792314eae4f7da77` | mesh, 1 group | 0.201 us | 0.147 us | positions none, the rest at most 0.005 % |

At 2560x1440 (native resolution), one pass each of seven of them (`ab5455fc6abb804f` timed on RTX 5070; the rest on RX 9060 XT):

| program | pack | here | apart |
| --- | --- | --- | --- |
| `2dc364df5d3278b8` | 1.399 ms | 1.013 ms | 1075 words, 14 by more than 4 % |
| `71883e40620a567a` | 1.188 ms | 0.387 ms | 265 words, none by more than 4 % |
| `34fb51b8a0312e82` | 0.755 ms | 0.574 ms | 8201 words, 48 by more than 4 % |
| `f0c91b4d2578f5bf` | 0.366 ms | 0.251 ms | the normal at 4 % of the points, at 0.2 % by more than 4 % |
| `488b12f581b37bfc` | 0.221 ms | 0.206 ms | 21 words, 2 by more than 4 % |
| `bad01f53f53248e5` | 0.082 ms | 0.083 ms | none |
| `ab5455fc6abb804f` (RTX 5070) | 0.839 ms | 0.203 ms | 0 in u0, 196 / 3,686,400 in u1 (RGBA8), 568 / 921,600 in u2 (R8) |

Compare at more than 2048 pixels too: from there on a half cannot hold every whole number. `71883e40620a567a` once cut the pixel's place there and
was wrong right of that column, which no narrower pass showed.

Tried and left out, slower than the pack's on RX 9060 XT: `57724872` +9 %, `11bbed94` +21 %, earlier Tequila `ab5455fc` +100 % (replaced by the rewrite above; RX 9060 XT untested), `0a5ecfee` +21 %, `0c02` +43 %,
`1171` +30 %, `5b6eed17` +20 %, `5c6224a6` +55 %, `bfad` +108 %; mesh `29f7805f` +21 %, `df4b2c77` +32 % (+415 % as it was), `a6a6702e` +16 %, `5cde73a5`.
Left out because the results differ and the reason is not known: `a53a7977` (-35 %, single points of the probes), `cb6adcc6`, `5cf00dc3`.

In the title, 1.1.4 beta 2 with VIrage, 1440p, FSR Quality, no frame generation, an earlier set of 24 took downtown from 21.41 to 19.72 ms and the Port Gellhorn road
from 19.17 to 17.95 ms. `39f0e9aeb156a61c` was removed after #888 fixed the same slow search in the translator for every card.

from 19.17 to 17.95 ms. Six of those are no longer here, and the 22 have not been timed in the title by themselves on RX 9060 XT. More than half of the gain came from
`39f0e9aeb156a61c`, which is here.

On an NVIDIA RTX 5070 (Windows 11, 1.1.6-beta.1 pack, 2560x1440 internal render resolution via 3840x2160) across two scenes (downtown and night fog), `191ecaed66eea3b1`, `b8f3f7979d6bbc50`, and `eae3498e6553afa8` are all bit-for-bit identical to the pack (`0` differing words, zero D3D12 debug complaints):

| program | what it does | downtown (pack -> here) | night fog (pack -> here) | apart |
| --- | --- | --- | --- | --- |
| `191ecaed66eea3b1` | tiled shadow cascades + contact shadows | 0.499 -> 0.150 ms (-70.0 %) | 1.341 -> 0.339 ms (-74.7 %) | none (bit-identical) |
| `b8f3f7979d6bbc50` | writes 16x16 raster tile classification lists | 0.134 -> 0.005 ms (-96.5 %) | 0.134 -> 0.005 ms (-96.5 %) | none (bit-identical) |
| `eae3498e6553afa8` | counts 16x16 raster tile classification bins | 0.133 -> 0.002 ms (-98.6 %) | 0.133 -> 0.002 ms (-98.5 %) | none (bit-identical) |

On the same RTX 5070 setup, all 13 original compute programs are faster than the pack (total 2.923 -> 2.163 ms, -26.0%, zero D3D12 debug complaints; `2da4beb386509b77`, `2f03a2df10503cef`, `84cab312955c0693`, `8f9eb68d0c6dd5cf`, `93cbd0fbe56c13e3` bit-identical, `bad01f53f53248e5` zero texture diffs, `71883e40620a567a` -63.8% with 288/3,686,400 words differing). Both enabled `.z` mesh variants (`792314eae4f7da77` -1.8%, `ea2eadde55090b27` -5.3%) produce bit-identical `SV_Position` and coverage at 2560x1440 (0 differing pixels); `4ee6e34d8e008c63` (+4.0%) and `b7a81f5b96f4ca93` (+8.0%) are kept on the pack version on NVIDIA.

On an NVIDIA RTX 5070 (Windows 11, 1.1.6-beta.1 pack, 2560x1440 internal render resolution via 3840x2160), `2561af9577c47289` (`ptfx_CS_lightAtlas_Sprite`) reduces isolated night-fog GPU time from `1.442 ms` to `0.025 ms` (-98.3%) with bit-identical output (`0` differing words, zero D3D12 debug complaints).
