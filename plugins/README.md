# Lighter plugins

A plugin adds a codec to Lighter without rebuilding it: a WebAssembly component that exports
the `codec-plugin` world in [`wit/lighter-plugin.wit`](wit/lighter-plugin.wit). Lighter loads
every `*.wasm` file in its plugin directory at startup:

| OS | Plugin directory |
| --- | --- |
| Windows | `%APPDATA%\Lighter\plugins\` |
| macOS | `~/Library/Application Support/Lighter/plugins/` |
| Linux | `~/.config/lighter/plugins/` |

The plugin's codec then behaves like a built-in one: it is routed by `sniff`, appears in the
desktop compartment, gets `--{id}.{param}` CLI flags and a web API schema, and its results go
through the same zero-regression check, atomic write and undo as every other file.

## Build one

[`example-jsonl-minify`](example-jsonl-minify) is a complete plugin (lossless JSON Lines
minifier). Start from a copy:

```sh
cd plugins/example-jsonl-minify
cargo build --release --target wasm32-wasip2      # rustup installs the target from rust-toolchain.toml
cp target/wasm32-wasip2/release/example_jsonl_minify.wasm "<plugin directory>/jsonl.wasm"
```

Any language that targets WASI 0.2 components works; bind against the WIT file.

## Contract

`info() -> plugin-info` is called once at load.

- `id`: lowercase `a-z`, `0-9` and single `-`, starting with a letter, at most 32 bytes. It must
  not equal a built-in codec id, a group id, another plugin's id, or `all`. It names the CLI
  scope (`--jsonl.drop-empty-lines`) and the session override key, so keep it stable.
- `group-id`: `images`, `docs`, `video`, `audio`, `misc`, or a new id (same rules, not the
  plugin's own `id`) that gets its own canvas band.
- `display-name`: short and uppercase (`JSONL`); empty means the id in uppercase.
- `extensions`: lowercase, no dot, at most 16 letters or digits each, first is canonical.
- `params`: at most 32. Keys are `a-z`, `0-9`, `_`, starting with a letter, and must not be a
  common key (`intensity`, `max_size`, `output`, `metadata`) or a key of the same group with a
  different kind. Labels are shown uppercase, at most 32 characters; help at most 240. Enum
  options need distinct letters/digits (`H.265` and `h265` collide).

A plugin whose description breaks a rule is not loaded; the reason is reported with its path.

`sniff(header) -> u8` gets the first ≤ 4 KiB of every file Lighter discovers and returns a
confidence: 0 = not mine, ≥ 200 for binary magic, ≤ 120 for text plausibility. The highest
confidence wins, ties go to the codec whose extensions match. It must be fast and pure. Each
call has 100 million fuel and 2 s; after 4 consecutive failures Lighter stops asking the plugin
until restart.

`compress(input, file-name, config) -> result<output, codec-error>` compresses one whole file.

- `config` holds every declared parameter (its default if the user set nothing) plus
  `intensity`, `max_size`, `output` and `metadata`.
- Return `output.extension` empty to keep the input's extension. Set it only for a format
  change; it must be 1–16 letters or digits.
- `notes` (at most 16, 200 characters each) are shown with the result.
- Return `codec-error` for files you cannot process: `corrupt` for malformed input,
  `unsupported` for valid input you do not handle. Messages reach the user; make them
  actionable (`line 3, column 7: expected ':'`).
- You do not need to check that the output is smaller: Lighter keeps the original whenever it
  is not.
- The `host` import offers `progress(0–100)` and `log(message)`.

## Sandbox

Each `compress` call runs in a fresh instance; `sniff` calls reuse pooled instances, so keep no
state between calls. Plugins get:

- **No ambient authority.** No preopened directories, environment variables, arguments,
  stdin, sockets or DNS. The wall clock reads 1970-01-01. Sleeping returns immediately.
  stdout/stderr are kept (16 KiB) for error reports and debug logs.
- **Memory:** 512 MiB in total per call. Input and output both live in it, so an input much
  larger than half of that fails with `limit-exceeded` unless the plugin works in place.
  Growing past the cap fails the way any allocation failure does (`memory.grow` returns -1):
  a plugin may return its own `limit-exceeded`; if it aborts instead, Lighter reports the
  memory limit.
- **CPU:** 10 billion fuel (about one unit per instruction) plus the same again per MiB of
  input.
- **Time:** 30 s plus 1 s per MB of input, enforced by epoch interruption; user cancellation
  stops a call within about 20 ms.

A trap, panic, `exit`, or any exceeded limit fails that one file with a clear message; Lighter
and the other files are unaffected. Imports outside WASI 0.2 and `lighter:plugin/host` make
the plugin fail to load.

## Compile cache

Compiled code is cached by SHA-256 of the plugin and the runtime configuration, so only the
first start after installing or updating a plugin pays for compilation. The cache lives in the
directory the host passes, else `$LIGHTER_PLUGIN_CACHE`, else `<plugin directory>/.cache`.
Entries are checksummed before use and removed after 30 days without use.
