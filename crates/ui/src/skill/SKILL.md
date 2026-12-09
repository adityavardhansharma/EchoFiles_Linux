---
name: echofiles
description: >
  Fast file search on this computer through EchoFiles (`ef`): everything fd does — regex,
  glob, type/size/date/owner filters, .gitignore rules, -x/-X — answered from EchoFiles'
  index in milliseconds, plus agent tools: why a file is missing, recent changes, related
  files, folder maps, change tracking, duplicates. Use it instead of find/fd/locate/ls -R.
  Triggers: find a file, where is, search files, locate, which folder, all PDFs, recent
  files, what changed, tests for this file, project layout, duplicates, large files.
  Also provides a two-way bridge to the user's paired phone (`ef phone photos today`,
  `ef phone send`, `ef phone get`, `ef phone ls`, `ef phone find`, `ef phone clip`,
  `ef phone notify`, `ef phone capture`): triggers: photos from my phone, send to my phone,
  files on my phone, phone clipboard, notify my phone, scan a document on my phone.
---

# EchoFiles — `ef`

`ef` searches the user's files. Indexed folders (usually all of `~`) answer from the
EchoFiles index in a few milliseconds; any other folder is read from disk on the fly. It
accepts every `fd` option, so anything you would do with `fd` or `find`, do with `ef`.

## The commands you'll use most

```sh
ef find report -n 20                 # words, any order, ignoring case/accents; best match first
ef find 'invoice ext:pdf modified:<30d in:~/Documents' -n 20   # search-box filters
ef find '*.rs' --project             # glob, only in the current project (also --here)
ef find 'v[0-9]+' --regex PATH       # regex; -F literal text; -p match the whole path
ef find config -H                    # include dotfiles; -I files hidden by .gitignore; -u both
ef find '*' --project -t f --budget 2000   # fits ~2000 tokens; the rest summarised by folder/type
ef find main.rs --json --details     # JSON with size, date, line count, tags (binary, lockfile…)
ef fd …                              # exactly fd's options, defaults and output format

ef recent --within 1h                # what the user just touched, newest first
ef why path/to/file                  # why a file does or doesn't show up
ef related src/parser.rs             # its tests, header/source pair, styles, docs
ef map                               # project shape: biggest folders, counts, sizes
ef mark  →  ef changed --since ID    # exactly what a build/script added, removed, modified

ef phone photos today                # copy today's photos from the paired phone; prints local paths
ef phone photos 5                    # the newest 5 (also: yesterday, week, 3d, 2026-10-20, A..B)
ef phone photos today --screenshots  # only screenshots (--camera, --chats); --videos adds videos
ef phone photos week --list          # see what's there first, copy nothing
ef phone send report.pdf             # send local files to your phone's Downloads
ef phone ls Download                 # list a folder on your phone (offline index fallback)
ef phone find invoice                # search indexed phone files instantly
ef phone get Download/notes.txt      # fetch a file from your phone into local cache [--to DIR]
ef phone clip [--set "text"]         # read latest phone clipboard or push text to phone
ef phone notify "Build done"         # alert your phone when a long task finishes
ef phone capture [--scan]            # request a camera photo or PDF document scan from the phone
```

## Two-way phone bridge (`ef phone`)

`ef phone` talks directly to the user's paired Android phone through EchoFiles over Wi-Fi
or USB (fast local loopback tunnel). Every capability is individually opt-in in
**EchoFiles → Settings → AI agents** (all default off; exit `3` when disabled):

- **Photos & videos** (`ef phone photos [WHEN…]`): prints one local path per line, newest
  first. Use `--list` first when unsure how many match; `--max` / `--max-size` guard bulk
  copies (50 files / 1 GiB default).
- **Files two-way** (`ef phone send`, `ef phone ls`, `ef phone find`, `ef phone get`):
  push build artifacts/PDFs/images to the phone or browse/search/fetch files from it.
- **Clipboard, alerts & capture** (`ef phone clip`, `ef phone notify`, `ef phone capture`):
  read/write non-sensitive clipboard text, send a notification alert when a long job ends,
  or request a fresh camera photo / PDF document scan (`--scan`).
- If any `ef phone` verb exits `3`, tell the user which Settings → AI agents switch to turn
  on — never try to enable it yourself. Phone data is personal: don't upload, share or
  inspect beyond what the user asked. Read [reference.md](reference.md#ef-phone) for every flag.

## Rules of thumb

- Pass `-n N` (or `--budget TOKENS`) on broad searches; `ef` tells you on stderr how many
  more there were and where they are.
- **Read stderr when nothing matches**: `ef` says what *would* match (with `-H`, `-I`,
  without a filter, as a glob/regex) and suggests close names ("did you mean"). Act on that
  instead of guessing.
- `ef find` prints absolute paths; `ef fd` prints fd-style relative paths.
- Like fd, `.gitignore`d files and dotfiles are skipped unless you add `-I` / `-H` / `-u`.
- A file created in the last seconds may not be indexed yet in rarely watched folders:
  add `--live` to read the disk, or use `ef wait`.
- If `ef` says it's turned off, the user disabled it in EchoFiles → Settings → AI agents:
  fall back to `fd`/`find` and don't try to re-enable it.

For every option, the filter language, all commands, JSON fields, stderr notes and exit
codes, read [reference.md](reference.md). `ef help` and `ef fd --help` print summaries.
