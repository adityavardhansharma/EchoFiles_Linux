# EchoFiles patch to iced_wgpu 0.14.0

Three targeted patches over upstream `iced_wgpu 0.14.0`:

1. `src/image/vector.rs`: Stop calling `usvg::fontdb::Database::load_system_fonts()` on the
   first SVG draw (EchoFiles SVGs contain no `<text>` elements; avoids ~450 ms Frame-1
   stall and a duplicate 714-font database in RAM).
2. `src/image/vector.rs`: Keep a bounded cross-frame LRU (~256 entries) in `vector::Cache`
   instead of evicting every SVG not drawn in the previous frame.
3. `src/image/atlas.rs`: Release trailing `Layer::Empty` 16 MiB VRAM atlas layers when
   texture allocations drop back down.
