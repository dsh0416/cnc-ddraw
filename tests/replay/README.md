# DirectDraw replay benchmark

The generator writes a fixture with two synthetic 1024×768 RGB565 surfaces and 64 frames of RGB565-to-XRGB blits. The player checks the destination pixels of every frame against a scalar reference, then warms up and times a fixed number of replays.

Run these commands from the repository root in a PowerShell 7 session configured with the Visual Studio x86 build tools and Python 3.

```powershell
cargo build --locked --release --target i686-pc-windows-msvc
$replay = 'target\ddraw-replay'
python tests\replay\make_fixture.py "$replay\synthetic-rgb565.ddrp"
cl /nologo /O2 /W4 /WX tests\replay\replay.c user32.lib "/Fo:$replay\replay.obj" "/Fe:$replay\replay.exe"
Copy-Item target\i686-pc-windows-msvc\release\ddraw.dll "$replay\ddraw.dll"

& "$replay\replay.exe" cpu "$replay\synthetic-rgb565.ddrp" 8
$env:WGPU_BACKEND = 'dx12'
& "$replay\replay.exe" present "$replay\synthetic-rgb565.ddrp" 8
```

`cpu` uses offscreen surfaces. `present` opens a window and flips after every blit. Both report frame throughput as CSV, including the verified sequence hash. Timings exclude fixture loading, surface initialization, verification and warmup.

To compare two builds, copy each x86 DLL beside the player as `ddraw.dll` in turn and run the same commands with the same fixture, repeat count and configuration. Check that the verified frame count and sequence hash match before comparing throughput.

### Texture reuse workloads

Pass a workload after the repeat count to reuse the fixture images in a different presentation pattern.

| Workload | Operations per iteration |
| --- | --- |
| `static` | Present the same XRGB front buffer again. |
| `patch` | Alternate the upper-left 32×32 pixels between two RGB565 sources, blit that patch to the XRGB front buffer and present it. |
| `flip` | Flip between two prefilled XRGB buffers without writing either one. |

```powershell
foreach ($mode in 'static', 'patch', 'flip') {
    & "$replay\replay.exe" present "$replay\synthetic-rgb565.ddrp" 8 $mode
}
```

The verification pass checks every pixel of each presented DirectDraw surface against its expected image. The CSV measures wall time spent issuing the DirectDraw operations, including any presentation backpressure. Shader presets can be selected with `shader=` in `ddraw.ini` beside the player. Use `cpu` with the same arguments for a windowless control that omits wgpu presentation.
