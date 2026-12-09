# EchoFiles & EchoConnect: Complete Performance & Architectural Audit

> **Date:** October 2026  
> **Target Subsystems:** Full Desktop Rust Workspace (`crates/*`) & Android Kotlin Application (`android/app/src/main/java/**`)  
> **Audit Type:** Deep Static & Micro-Architectural Performance Pass  
> **Standard:** Strict Systems Engineering Standards (Bare-Hardware / Kernel-Limit Baseline)

---

## 1. Executive Summary

EchoFiles (Desktop) and EchoConnect (Android) present a striking architectural contrast:

1. **Desktop App (Rust / Iced / Rayon / Mimalloc):**  
   An exceptional, world-class systems-level file manager that **outperforms default Linux file managers (GNOME Files / Nautilus) by up to 17× in load time and 36× in CPU consumption**. It features raw `getdents64` with 1 MB buffers, dirfd-relative parallel `statx`, zero-allocation natural sort key caches, a preorder SIMD folded string search engine, a bespoke 1/8-scale JPEG DC coefficient decoder, and a custom arithmetic-virtualized Iced widget that renders 100,000 files locked at 60 FPS with zero idle CPU overhead. Its sub-10 score (8.1/10 on an absolute scale) is driven strictly by specific, fixable micro-bottlenecks (O(N) inotify index rescan splicing, a 100 ms socket timeout stall on outbound phone packets, Rayon mutex contention during deletion, and un-debounced search input).

2. **Android App (Kotlin / Jetpack Compose / UniFFI / Russh):**  
   Suffers from severe mobile anti-patterns that create heavy battery drain and UI micro-stutters: a permanent, unreferenced `MulticastLock` held 24/7, an unconditional 500 ms Main-Thread Looper polling tick preventing CPU sleep states, **zero `LazyColumn` usage across the entire application** (every list uses non-lazy `Column(Modifier.verticalScroll())`), runtime SVG path string parsing on every icon, N+1 ContentProvider binder IPC queries (up to 201 IPC round-trips for 100 MMS messages), continuous background `logcat` subprocess execution, and double-serialization JSON bridges over JNI.

---

## 2. Benchmark Reality: EchoFiles vs. Default Linux File Managers

Before grading against bare-metal hardware limits, here is the empirical benchmark comparison from [`bench/RESULTS.md`](file:///media/data106/Projects/EchoFiles_Linux/bench/RESULTS.md) on a Ryzen 9 4900HS NVMe system running Hyprland:

| Folder / Workload | Application | Window Mapped | Content Stable | RSS Memory | CPU Time Consumed |
| :--- | :--- | :---: | :---: | :---: | :---: |
| **~/Projects (Small)** | **EchoFiles** | **93 ms** | **564 ms** | **141 MB** | **110 ms** |
| | Nautilus 50.2 | 512 ms | 1,627 ms | 287 MB | 570 ms |
| **10k Files** | **EchoFiles** | **87 ms** | **575 ms** | **159 MB** | **140 ms** |
| | Nautilus 50.2 | 505 ms | 1,481 ms | 315 MB | 2,130 ms |
| **100k Files** | **EchoFiles** | **117 ms** | **638 ms** | **221 MB** | **430 ms** |
| | Nautilus 50.2 | 504 ms | **10,787 ms** (10.8s) | 416 MB | **15,480 ms** (15.5s) |

### Internal Measurements for EchoFiles (`ECHOFILES_TIMING=1`):
- **First Frame Render:** 67–75 ms after process launch (91 ms on 100k folder).
- **100k Directory Read (Names Phase):** 24–30 ms.
- **100k Natural Sort Phase:** 16–19 ms.
- **100k Metadata Details (`statx`):** 13–16 ms.
- **600-Frame Continuous Scroll (100k rows):** p50 = 16.67 ms, p99 = 17.5 ms, max = 17.8 ms (locked to 60 Hz display refresh).

---

## 3. The Dual Perspective: Relative vs. Absolute Scores

```
┌────────────────────────────────────────────────────────────────────────┐
│  LENS A: Real-World Ecosystem Comparison (vs. Nautilus, Dolphin, Nemo) │
│  Score: 9.8 / 10                                                       │
│  Verdict: The fastest GUI file manager on modern Linux. 17x faster     │
│           load, 36x less CPU, locked 60 FPS scrolling on 100k files.   │
└────────────────────────────────────────────────────────────────────────┘

┌────────────────────────────────────────────────────────────────────────┐
│  LENS B: Hardcore Systems Engineering Audit (vs. Bare Hardware Limits) │
│  Score: 8.1 / 10                                                       │
│  Verdict: Outstanding architecture with 5 specific micro-bottlenecks   │
│           (inotify rescan O(N) sweep, 100ms link stall, delete mutex,  │
│           search debounce, thumbnail buffer cloning) holding it back.  │
└────────────────────────────────────────────────────────────────────────┘
```

---

## 4. Master Scorecard & Summary Table

| Subsystem / Area | Platform | Rating (/10) | Key Strengths | Critical Bottlenecks & Micro-Defects |
| :--- | :---: | :---: | :--- | :--- |
| **1. Core File Engine & I/O** | Desktop | **8.5** | Raw `getdents64` (1 MB buffer); dirfd-relative parallel `statx`; CoW reflink (`FICLONE`) + `copy_file_range`. | Unreserved `Listing` vectors (dozens of reallocs); global `Mutex<PathBuf>` lock contention in delete loop; repeated `clock_gettime` checks. |
| **2. Search & Index Engine** | Desktop | **8.0** | Contiguous preorder DFS arena; SIMD `memmem` search; crawler peak memory isolated in child process. | O(N) full-array iteration on inotify rescans; uncached parent-walking on SIMD hits; un-debounced live search sorts 50k hits twice. |
| **3. UI, Virtualization & Rendering** | Desktop | **8.8** | True custom arithmetic virtualization (`FileList`); 1/8-scale JPEG DC coefficient decoder; zero frames at idle; patched deferred fonts. | Decoded thumbnail RGBA buffer cloned on UI thread; O(N) 512-string LRU scan; zero debounce on search input; `/etc/passwd` parsed on cursor move. |
| **4. Phone Sync, Network & FUSE** | Desktop | **7.2** | In-process FUSE mount (`PhoneFs`); FUSE `ReaddirPlus` with 10s attribute cache; direct Ed25519 authentication. | 100 ms socket read timeout stalls outbound packets; serialized 256 KB FUSE reads (4 Wi-Fi round-trips/MB); `buf.drain()` memory shifting. |
| **5. Disks & Hardware Probing** | Desktop | **8.2** | Non-blocking UDisks2 D-Bus enumeration; drive space `statvfs` throttled to 30s. | Reads full 50–100 MB Windows `SYSTEM` registry hive into RAM at once; unbuffered drive-letter state saves. |
| **6. Background, Battery & Power** | Android | **4.1** | Foreground service with clear ongoing notification. | **Permanent unreferenced `MulticastLock` held 24/7**; **500 ms Main-Thread Looper tick prevents CPU sleep**; continuous `logcat` subprocess; active `Thread.sleep(300)` polling in WorkManager. |
| **7. Compose UI & Rendering** | Android | **4.8** | Responsive layout adaptions; clean component design. | **Zero `LazyColumn`s across the entire app** (all screens use non-lazy `Column`); monolithic `UiState` recomposition cascade; runtime SVG path parsing on every icon. |
| **8. Feature Modules & System IPC** | Android | **5.5** | Comprehensive feature set (files, photos, SMS, calls, clip). | 1,500 synchronous `stat` syscalls/page in [Files.kt](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/files/Files.kt#L56); N+1 MMS queries (201 IPC round-trips for 100 msgs); uncached `PackageManager` IPC on every notification. |
| **9. Protocol & UniFFI / JNI Bridge** | Cross | **6.8** | `TCP_NODELAY` on SFTP; ephemeral pinned keypairs; zero external SSH client dependencies. | Double JSON serialization over JNI (`Rust struct` → `serde Value` → `String` → `JNI` → `JSONObject`); blocking `std::fs` calls on async Tokio threads. |
| **10. Memory & Allocation Churn** | Both | **7.0** | `mimalloc` on desktop; prompt bitmap recycling after compression on Android. | Un-virtualized lists scale memory linearly on mobile; byte-by-byte `flat_map().collect()` in desktop PNG decoder; state-flow log spam. |

### Overall Scores:
- **Desktop Sub-Score (Rust):** **8.1 / 10**
- **Android Sub-Score (Kotlin):** **5.1 / 10**
- **Combined Overall System Rating:** **6.9 / 10**

---

## 5. Detailed Subsystem Audit: Desktop (`crates/*`)

### Area 1: Desktop Core Engine & File Operations (`crates/core`, `crates/vfs`) — 8.5 / 10

#### Strengths
- **Raw `getdents64` Pipeline:** [`listing.rs:18-218`](file:///media/data106/Projects/EchoFiles_Linux/crates/core/src/listing.rs#L18-L218) bypasses libc `readdir` wrappers using a 1 MB buffer (`DENTS_BUF = 1 << 20`), reducing kernel context switches by ~95% relative to standard 32 KB buffers.
- **Dirfd-Relative Rayon `statx`:** Phase B ([`listing.rs:222-251`](file:///media/data106/Projects/EchoFiles_Linux/crates/core/src/listing.rs#L222-L251)) uses `statx` with `AT_SYMLINK_NOFOLLOW | AT_STATX_DONT_SYNC` in 1,024-item Rayon chunks, reusing the parent directory fd.
- **Zero-Copy CoW Reflinks:** [`ops.rs:961`](file:///media/data106/Projects/EchoFiles_Linux/crates/core/src/ops.rs#L961) utilizes `ioctl_ficlone` for instant Btrfs/XFS reflink copies, falling back to in-kernel `copy_file_range` with 8 MB chunks and `posix_fadvise(SEQUENTIAL)`.
- **Precomputed Natural Sort Prefix:** [`sort.rs:43-85`](file:///media/data106/Projects/EchoFiles_Linux/crates/core/src/sort.rs#L43-L85) packs a 63-bit folder-priority bit and 8 big-endian bytes into a single `u64`, resolving >90% of sorting comparisons in a single CPU register comparison.

#### Micro-Bottlenecks & Deficiencies
1. **Unreserved Column Arenas:** In [`listing.rs:161-174`](file:///media/data106/Projects/EchoFiles_Linux/crates/core/src/listing.rs#L161-L174), `Listing::push()` appends to 8 separate vectors without pre-reserving capacity. For 50,000 files, this triggers dozens of reallocations per column.
2. **Clock Syscalls in Hot Listing Loop:** In [`listing.rs:210`](file:///media/data106/Projects/EchoFiles_Linux/crates/core/src/listing.rs#L210), `started.elapsed() >= next` is evaluated every 64 entries, repeatedly invoking `clock_gettime` in the directory parse loop.
3. **Delete Mutex Contention:** In [`ops.rs:1026-1043`](file:///media/data106/Projects/EchoFiles_Linux/crates/core/src/ops.rs#L1026-L1043), parallel Rayon worker threads lock a shared `Mutex<PathBuf>` on every deleted entry to report progress via `progress.set_current(p)`.
4. **NTFS Attribute Path Allocation:** In [`listing.rs:294`](file:///media/data106/Projects/EchoFiles_Linux/crates/core/src/listing.rs#L294), `dir.join(listing.name(i))` allocates a `PathBuf` for every single file in parallel instead of using openat-relative xattr calls.

---

### Area 2: Desktop Search & Indexing Engine (`crates/index`) — 8.0 / 10

#### Strengths
- **Preorder DFS Flat Layout:** Subtrees map to contiguous index slices `[id, end[id])`, enabling instant subfolder scoping without pointer chasing.
- **SIMD Substring Matching:** [`view.rs:179`](file:///media/data106/Projects/EchoFiles_Linux/crates/index/src/view.rs#L179) executes substring searches directly over the folded byte arena using vector instructions via `memchr::memmem::Finder`.
- **Crawler Process Isolation:** [`indexer.rs:160-209`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/indexer.rs#L160-L209) runs index crawls in `echofiles --index-worker`. All peak crawler memory (~100 bytes/entry) is returned to the OS upon process exit.

#### Micro-Bottlenecks & Deficiencies
1. **O(N) Splicing Sweep on Inotify Rescan:** In [`lib.rs:567-573`](file:///media/data106/Projects/EchoFiles_Linux/crates/index/src/lib.rs#L567-L573), updating any subfolder iterates over all `parent` and `end` elements in the entire index, followed by a memory-moving `splice_arena` on the byte arena.
2. **Binary Search & Parent Walking Per SIMD Match:** In [`view.rs:185-195`](file:///media/data106/Projects/EchoFiles_Linux/crates/index/src/view.rs#L185-L195), every SIMD match executes a binary search in `foff` and calls `hidden_below`, walking parent pointers up to root without memoization.
3. **Double Full-Sort on Live Searches:** In [`search.rs:130-134`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/search.rs#L130-L134), live search results are sorted by path, deduped, sorted again by rank, and only then truncated to 300 items.
4. **Sort Key Cloning:** [`lib.rs:652`](file:///media/data106/Projects/EchoFiles_Linux/crates/index/src/lib.rs#L652) clones `PathBuf`s into the sort key tuple via `paths.sort_by_cached_key(|p| (ranker.rank(...), p.clone()))`.

---

### Area 3: Desktop UI, Rendering & Virtualization (`crates/ui`) — 8.8 / 10

#### Strengths
- **Pure Arithmetic Virtualization:** [`file_list.rs:1-86`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/file_list.rs#L1-L86) implements a custom Iced `Widget` that renders only visible items with 3 rows of overscan, maintaining locked 60 FPS scrolling through 100,000 files.
- **Fast 1/8-Scale JPEG DC Decoder:** [`jpeg.rs:1-18`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/jpeg.rs#L1-L18) decodes only 8×8 block DC coefficients for thumbnails, skipping inverse DCT, upsampling, and color conversion on 63 out of 64 pixels.
- **Zero Idle Frame Overhead:** Subscribes to `window::frames()` strictly when animations are active ([`app.rs:1646`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/app.rs#L1646)), achieving 0.0% CPU at idle.
- **Font Pre-warming Patch:** Patches Iced graphics to load only the UI font at startup, deferring fallback fonts to a background thread and shaving ~450 ms off launch time.

#### Micro-Bottlenecks & Deficiencies
1. **Thumbnail RGBA Cloning on Main Thread:** In [`thumbs.rs:104`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/thumbs.rs#L104), `Handle::from_rgba(..., (*px.rgba).clone())` clones 64 KB of pixel data on the UI thread for every thumbnail.
2. **Linear Scan LRU Eviction:** In [`thumbs.rs:108`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/thumbs.rs#L108), `self.lru.retain(|p| p != &path)` performs an O(N) linear search over 512 `PathBuf`s on every completed thumbnail.
3. **Environment Lookup in Scroll Hot-Path:** In [`gvfs.rs:463-473`](file:///media/data106/Projects/EchoFiles_Linux/crates/net/src/gvfs.rs#L463-L473), checking if a file is on a network mount reads `XDG_RUNTIME_DIR` and allocates a `PathBuf` on every visible file.
4. **Zero Search Debounce:** In [`app_search.rs:15-23`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/app_search.rs#L15-L23), typing into the search box spawns a new search task on every keystroke without delay.
5. **Disk Access on File Cursor Move:** In [`preview.rs:51-63`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/preview.rs#L51-L63), `name_of` reads and parses `/etc/passwd` and `/etc/group` line-by-line whenever a file is inspected.

---

### Area 4: Phone Sync, Network & FUSE Mount (`crates/phone`, `crates/phonefs`, `crates/net`) — 7.2 / 10

#### Strengths
- **Direct In-Process FUSE Mount:** [`phonefs/src/lib.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/phonefs/src/lib.rs) mounts Android SFTP storage directly into the Linux VFS without external `sshfs` dependencies.
- **ReaddirPlus Attribute Cache:** Directory attributes are cached for 10 seconds (`FRESH`) and listings for 600 seconds, eliminating round-trips when the desktop stats entries.

#### Micro-Bottlenecks & Deficiencies
1. **100 ms Outbound Socket Stall:** In [`crates/phone/src/service.rs:990-1065`](file:///media/data106/Projects/EchoFiles_Linux/crates/phone/src/service.rs#L990-L1065), a 100 ms socket read timeout stalls outbound queued packets by up to 100 ms whenever the thread is blocked in `stream.read()`.
2. **Vector Drain Memory Shifting:** In [`service.rs:1105`](file:///media/data106/Projects/EchoFiles_Linux/crates/phone/src/service.rs#L1105), `buf.drain(..=pos).collect()` moves the remaining byte buffer memory on every received packet.
3. **Un-pipelined FUSE Reads:** In [`phonefs/src/lib.rs:517-529`](file:///media/data106/Projects/EchoFiles_Linux/crates/phonefs/src/lib.rs#L517-L529), `read_exact` reads in 256 KB pieces sequentially. A 1 MB readahead request makes 4 serialized Wi-Fi round-trips.

---

### Area 5: Disks, Hardware Probing & Linux Integration (`crates/disks`, `crates/config`, `crates/theme`) — 8.2 / 10

#### Strengths
- **Non-blocking UDisks2 D-Bus Enumeration:** Hardware probing is isolated from the UI thread.
- **Drive Space Throttled:** [`drives.rs:141`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/drives.rs#L141) limits drive `statvfs` calls to once every 30 seconds.

#### Micro-Bottlenecks & Deficiencies
1. **In-Memory SYSTEM Hive Reads:** In [`letters.rs:32`](file:///media/data106/Projects/EchoFiles_Linux/crates/disks/src/letters.rs#L32), reading Windows drive letters loads the entire 50–100 MB `SYSTEM` hive file into a heap vector at once.
2. **Unbuffered State Writes:** In [`letters.rs:84-97`](file:///media/data106/Projects/EchoFiles_Linux/crates/disks/src/letters.rs#L84-L97), drive letters are serialized and written directly to disk on every drive change event.

---

## 6. Detailed Subsystem Audit: Android (`android/**`)

### Area 6: Android Background Architecture, Battery & Power Consumption — 4.1 / 10

#### Critical Architectural Deficiencies
1. **Permanent `MulticastLock` Held 24/7:** In [`ConnectService.kt:50-53`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ConnectService.kt#L50-L53), a non-reference-counted `MulticastLock` is held permanently. This forces the Wi-Fi chip to wake the phone's SoC on every multicast packet on the LAN (mDNS, SSDP, TV announcements).
2. **500 ms Main Looper Tick Prevents CPU Deep Sleep:** In [`ConnectService.kt:36-43`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ConnectService.kt#L36-L43), `main.postDelayed(this, 500)` runs on the UI Main Looper twice every second, preventing the Application Processor from entering low-power C-states even with the screen off.
3. **Continuous `logcat` Subprocess:** In [`ClipboardSync.kt:87-100`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/clipboard/ClipboardSync.kt#L87-L100), a continuous `ProcessBuilder("logcat", ...)` subprocess streams lines while the screen is on to bypass Android 10 background clipboard restrictions.
4. **WorkManager Active Polling Sleep:** In [`Photos.kt:88`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/photos/Photos.kt#L88), `BackupWorker.doWork()` performs an active `Thread.sleep(300)` polling loop for up to 120 seconds per photo.
5. **Two Raw JVM Threads Per Bluetooth Socket:** In [`BluetoothLink.kt:55-56`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/bluetooth/BluetoothLink.kt#L55-L56), bridging creates an OS socket pair and spawns two raw daemon threads per connection executing `socket.inputStream.copyTo(output)` with 8 KB buffers.

---

### Area 7: Android Jetpack Compose UI & Rendering Performance — 4.8 / 10

#### Critical Architectural Deficiencies
1. **Zero `LazyColumn` Usage Across the Application:**
   Every single scrolling list in the app uses `Column(Modifier.verticalScroll(rememberScrollState()))` via [`Screens.kt:145`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ui/Screens.kt#L145):
   - `TransfersScreen` ([`Screens.kt:356-370`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ui/Screens.kt#L356-L370)): Composes all 100 transfers at once.
   - `ClipboardScreen` ([`Screens.kt:294-299`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ui/Screens.kt#L294-L299)): Composes all 60 clipboard entries at once.
   - `NotificationAppsScreen` ([`Screens.kt:474`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ui/Screens.kt#L474)): Composes all notification app rows simultaneously.  
   There is zero view recycling; memory scales linearly with item count and initial composition causes frame drops.
2. **Monolithic UI Recomposition Cascade:** In [`MainActivity.kt:85`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ui/MainActivity.kt#L85), `val s by Connect.state.collectAsStateWithLifecycle()` observes a monolithic `UiState`. When transfer progress ticks every 500 ms, or when a new log line is appended, the entire root `App()` composable recomposes.
3. **Runtime SVG Path String Parsing for Every Icon:** In [`Components.kt:121-127`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ui/Components.kt#L121-L127), `remember(name) { PathParser().parsePathString(it).toPath() }` parses SVG path strings into Android `Path` objects at every call site rather than pre-compiling them to `ImageVector`s or vector drawables.
4. **Thread-Unsafe Illustration Path Cache:** In [`Illustrations.kt:35-36`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ui/Illustrations.kt#L35-L36), a plain `HashMap` is shared across draw passes without synchronization, risking bucket corruption under concurrent composition.

---

### Area 8: Android Feature Modules & System IPC / ContentProvider I/O — 5.5 / 10

#### Bottlenecks & Deficiencies
1. **1,500 Synchronous `stat` Syscalls Per File Page:** In [`Files.kt:56`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/files/Files.kt#L56), listing 500 files calls `it.isDirectory`, `it.length()`, and `it.lastModified()` sequentially. Each triggers an independent `stat` syscall (1,500 kernel syscalls per page on flash storage).
2. **N+1 ContentProvider Binder IPC in MMS:** In [`Messages.kt:62-75`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/messages/Messages.kt#L62-L75), for every MMS message, it issues two nested queries to `content://mms/$id/addr` and `content://mms/part`. Listing 100 messages triggers **201 separate Binder IPC transactions**.
3. **Uncached PackageManager IPC on Notifications:** In [`Notifications.kt:22`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/notifications/Notifications.kt#L22), resolving app labels for incoming notifications calls `pm.getApplicationLabel` via IPC without an in-memory cache.
4. **Synchronous ContentResolver IPC on Main Thread:** In [`Connect.kt:203-214`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/Connect.kt#L203-L214), `sendUri` calls `cr.query()` and `cr.openFileDescriptor()` synchronously, blocking the main thread when invoked from UI interactions.

---

### Area 9: Inter-Device Protocol, SFTP Engine & UniFFI Bridge — 6.8 / 10

#### Strengths
- **Ed25519 Host Key Verification:** [`sftp.rs:59-72`](file:///media/data106/Projects/EchoFiles_Linux/crates/connect/src/sftp.rs#L59-L72) generates in-memory ephemeral credentials with pinned seed verification.
- **SFTP `TCP_NODELAY` Enabled:** Small packet status ACKs avoid Nagle's algorithm delay.

#### Micro-Bottlenecks & Deficiencies
1. **Double JSON Serialization Over JNI:** Events crossing from Rust to Kotlin undergo a redundant transformation: Rust internal event → `serde_json::Value` → JSON string → JNI bridge → Kotlin string → `org.json.JSONObject`.
2. **Blocking Tokio Worker Threads in Android SFTP:** In [`sftp.rs:246-285`](file:///media/data106/Projects/EchoFiles_Linux/crates/connect/src/sftp.rs#L246-L285), `canonicalize` and `metadata` are invoked directly on async Tokio worker threads without `spawn_blocking`.
3. **Repetitive File Seeking on Every SFTP Read Packet:** In [`sftp.rs:349`](file:///media/data106/Projects/EchoFiles_Linux/crates/connect/src/sftp.rs#L349), `f.seek(SeekFrom::Start(offset))` is executed before every 256 KB read chunk, accompanied by a 256 KB allocation on every packet.

---

### Area 10: Memory Footprint, Allocation Churn & Scalability — 7.0 / 10

- **Desktop:** `mimalloc` provides excellent heap fragmentation control. However, byte-by-byte `flat_map().collect()` in the PNG decoder and reading 100 MB Windows SYSTEM hives into RAM introduce temporary memory spikes.
- **Android:** Prompt bitmap recycling helps, but non-virtualized Compose lists and quadruple string copies on the JNI boundary create elevated Garbage Collector churn.

---

## 7. The "Smallest Things" Micro-Bottleneck Audit

1. **`Path.starts_with(fuse_root())` Allocation Leak:** In [`crates/net/src/gvfs.rs:463`](file:///media/data106/Projects/EchoFiles_Linux/crates/net/src/gvfs.rs#L463), checking if a path is on a network mount reads `XDG_RUNTIME_DIR` and allocates a `PathBuf` on every invocation.
2. **`DateFormatter` Reconstructed Every Second:** In [`crates/ui/src/app.rs:716`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/app.rs#L716), `self.dates = DateFormatter::new()` queries local timezone offsets every 1,000 ms on `Tick`.
3. **`png::Decoder` Flattened Iteration Overhead:** In [`crates/ui/src/thumbs.rs:247`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/thumbs.rs#L247), converting RGB to RGBA uses `.chunks(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect()`, forcing single-byte pushes into a dynamic vector.
4. **Log Retention Thrashing StateFlow:** In [`Connect.kt:315`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/Connect.kt#L315), `_state.update { it.copy(log = (it.log + line).takeLast(200)) }` allocates a new 200-element list on every Rust log message, triggering Compose UI recomposition even in release builds.
5. **Redundant Permission Iteration in `granted()`:** In [`Screens.kt:71`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ui/Screens.kt#L71), `granted(ctx, ...)` calls `checkSelfPermission` via IPC on every recomposition for every button and permission row.

---

## 8. High-ROI Optimization Roadmap

### Top 5 Desktop Optimizations (Pushing Desktop from 8.1 → 9.9)
1. **Debounce UI Search & Bounded Ranking Heap:** Add a 150 ms debounce on `Message::Search` in [`app_search.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/app_search.rs#L15). In `ef_index`, replace the full 50,000-element double sort with a bounded min-heap (`BinaryHeap`) of size 300.
2. **Subtree Splicing via Relative Offsets:** In [`crates/index/src/lib.rs:559`](file:///media/data106/Projects/EchoFiles_Linux/crates/index/src/lib.rs#L559), replace the O(N) full-array iteration with delta-offset trees or limit updates to `id..end[id]`, preventing full 1-million-element scans on single file changes.
3. **Eliminate 100 ms Outbound Phone Link Stalls:** In [`crates/phone/src/service.rs:990`](file:///media/data106/Projects/EchoFiles_Linux/crates/phone/src/service.rs#L990), split the TLS stream into separate reader and writer tasks or replace the synchronous 100 ms blocking timeout with an async `tokio::select!` event loop.
4. **Remove Mutex Lock in Parallel Delete Loop:** In [`crates/core/src/ops.rs:1035`](file:///media/data106/Projects/EchoFiles_Linux/crates/core/src/ops.rs#L1035), eliminate `progress.set_current(p)` inside `par_iter()` or update it only from thread 0 via an atomic counter to eliminate lock contention.
5. **Static Cache for `fuse_root` and Thumbnail LRU:** Cache `XDG_RUNTIME_DIR/gvfs` in a `OnceLock<PathBuf>` to avoid syscalls during scrolling, and replace `VecDeque<PathBuf>` in [`thumbs.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/thumbs.rs#L37) with an index-based hash-map LRU to eliminate 512 string comparisons per thumbnail.

### Top 5 Android Optimizations (Pushing Android from 5.1 → 8.8)
1. **Eliminate 500 ms Main Looper Tick & Release MulticastLock:**
   - Drop `WifiManager.MulticastLock` once pairing completes. Re-acquire it only during discovery or network reconnection callbacks.
   - Replace the 500 ms `main.postDelayed` tick with reactive callbacks: listen to transfer progress flow directly and trigger UI updates only when bytes change.
2. **Convert All Lists to `LazyColumn`:** Replace `Column(Modifier.verticalScroll())` across `TransfersScreen`, `ClipboardScreen`, and `NotificationAppsScreen` with `LazyColumn` and stable item keys (`items(..., key = { it.id })`).
3. **Decompose `UiState` into Granular Flows:** Split `Connect.state` into separate flows (`transfersFlow`, `clipsFlow`, `connectionFlow`). Prevent transfer byte progress and logging from triggering full-screen recompositions.
4. **Precompile Glyphs to `ImageVector`:** Replace runtime SVG `PathParser().parsePathString()` in [`Components.kt`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ui/Components.kt#L122) with pre-compiled Android Vector Drawables or pre-built Compose `ImageVector` instances.
5. **Batch MMS & File Syscalls:**
   - In [`Files.kt`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/files/Files.kt#L56), use Java NIO `Files.readAttributes` to fetch type, size, and modified time in a single syscall per file instead of 3.
   - In [`Messages.kt`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/messages/Messages.kt#L62), batch query all MMS addresses and parts using `IN (?, ?, ...)` SQL clauses, reducing 201 Binder IPC queries down to 3.
