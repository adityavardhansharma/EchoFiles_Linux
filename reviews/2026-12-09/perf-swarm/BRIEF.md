# Perf swarm brief (read fully before starting)

You are one of 50 read-only auditors on **EchoFiles**, a Linux desktop file manager in Rust
(iced 0.14 + wgpu, rayon, mimalloc) at `/media/data106/Projects/EchoFiles_Linux`.
Workspace crates live in `crates/*`. The app starts at login and stays resident; the `ef` CLI
queries the warm app over a socket instead of re-loading the index. Release profile: fat LTO,
codegen-units=1, panic=unwind.

Goal: find concrete ways to **cut RAM, GPU, CPU and memory-bandwidth use and make the app faster**
(startup, idle, scrolling, navigation, search, thumbnails, file ops, phone/cloud sync) inside
**your slice only**. Think like a systems engineer: allocations per frame, clones of big
structs, `Vec`/`String` growth, `Arc` vs copies, per-frame `view()` cost in iced, cache sizes
and eviction, texture/image handle lifetimes, GPU uploads, redundant redraws/subscriptions,
timers that wake an idle app, busy loops, blocking I/O on the UI thread, syscall counts,
thread counts and stack sizes, lock contention, O(n²) paths, data layout (SoA, interning,
small-string, bitsets), serialization cost, and redesigns where a different structure wins big.

## Hard rules
- **READ ONLY.** Do not edit, create, or delete any file except your one report file.
  No `git` writes, no `cargo build/run/test/bench` (49 others are running; builds would melt
  the machine). Use `rg`, `sed -n`, `cat`, reading only. You may read files outside your slice
  to understand callers/callees, but report findings only about your slice.
- Prior audits exist: `perf-gem.md`, `deep-optimization-audit.md`, `arch-gem.md` (repo root).
  Many of their claims may be stale or already fixed. If you repeat one, **verify it against
  the current code** and say "confirmed still present" or "already fixed". No unverified claims.
- Every finding must cite `path:line` from the code as it is now and quote the key line(s).
  No speculation without evidence. If your slice is already tight, say so — an honest
  "nothing big here" beats invented issues.

## Report: write exactly one file
`/media/data106/Projects/EchoFiles_Linux/reviews/2026-12-09/perf-swarm/<NN>-<slug>.md`
(NN and slug are given in your task). Format:

```
# <NN> <slice name>
Files read: <list with line ranges>
Verdict: <one sentence: how much headroom this slice has>

## Findings (ranked, biggest win first)
### F1. <title>
- Resource: RAM | GPU | CPU | latency | I/O | wakeups (pick all that apply)
- Where: path:line (+ quoted code)
- Problem: what happens now and when (hot path? per frame? per file? at startup? idle?)
- Idea: the change / redesign, concrete enough to implement
- Est. impact: e.g. "~40 MB less RSS with 1M indexed files", "removes 1 alloc per row per frame"
- Effort: S | M | L      Risk: low | med | high (what could break)
- Confidence: high | med | low

## Redesign idea (optional)
One bigger structural change for this slice if you see one, with tradeoffs.

## Prior-audit check
Claims from earlier audits about this slice and whether they still hold.
```

Aim for 3–10 real findings. Depth over breadth. When finished, reply with just the report path
and your top 3 findings in one line each.
