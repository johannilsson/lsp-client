# lsp-client

A minimal CLI for querying a Language Server Protocol (LSP) server. Designed to be called by AI applications that need language intelligence (hover, definitions, references, diagnostics, completions) without bundling their own LSP client.

## Install

```sh
cargo install --path .
```

## Usage

```sh
lsp-client [OPTIONS] <COMMAND>

Commands:
  query         Run an LSP query against a file or workspace
  session       Manage the persistent LSP session daemon
  capabilities  List capabilities reported by the server
```

### Query subcommands

```
lsp-client query hover             <file> <line> <col>
lsp-client query definition        <file> <line> <col>
lsp-client query implementation    <file> <line> <col>
lsp-client query type-definition   <file> <line> <col>
lsp-client query incoming-calls    <file> <line> <col>
lsp-client query outgoing-calls    <file> <line> <col>
lsp-client query references        <file> <line> <col>
lsp-client query symbols           <file>
lsp-client query workspace-symbols <query>
lsp-client query diagnostics       <file> [--all]
lsp-client query completion        <file> <line> <col>
lsp-client query signature-help    <file> <line> <col>
lsp-client query code-action       <file> <line> <col>
lsp-client query rename            <file> <line> <col> <new-name>
lsp-client query semantic-tokens   <file>
lsp-client query inlay-hints       <file> [--start-line N] [--end-line N]
```

Lines and columns are 1-based; a column counts characters. A position can also be written the way compilers and grep print one, or by name instead of a column:

```sh
lsp-client query hover src/main.rs:12:9               # same as src/main.rs 12 9
lsp-client query definition src/main.rs:12 --symbol total
lsp-client query rename src/main.rs 12 sum --symbol total
```

`query rename` does not change any file: it prints each place the rename would change as `path:line:col  old → new`. The server's edits are applied to the file on disk to show the whole new name, since a server may send only part of it (kotlin-lsp renames `result` to `total` by deleting `resul` and inserting `otal`). `--json` returns the server's edits as they are.

`--symbol` uses the first occurrence of the name on that line, as a whole identifier (so `total` does not match inside `total_of`), and says so on stderr when the line has it more than once. When a position query finds nothing, a note on stderr says what is at the position, such as `no symbol at 12:4 (whitespace); nearest identifier: total at 12:9`, so a wrong column is not mistaken for "there is no definition". stdout and `--json` are not affected.

### Session subcommands

```
lsp-client session start      Start a persistent daemon for this workspace
lsp-client session status     Show daemon status (PID, socket, uptime)
lsp-client session stop       Stop the daemon
lsp-client session wait-ready Wait until the server has finished indexing
```

A daemon can take a while to start: the server first has to answer `initialize`, which took minutes for kotlin-lsp on a first import. Meanwhile `session status` shows `status: starting`, with the PID of the daemon and of the server, and `session stop` stops both. `session start` and queries for the same workspace wait for that daemon instead of starting a second one, and `session start` with a daemon already running says so.

`session wait-ready` and `session start --wait` exit with 2 if the server is still busy when the timeout runs out, and with 3 if the project was not imported. The daemon keeps running in both cases.

kotlin-lsp reports a project that was not imported in two ways, and both give exit code 3 and a warning that says what happened:

- **The import failed**, for example `project import failed for /my/project/: Gradle sync failed`. Queries then return little or nothing. The server log has the details (`--verbose` prints its path).
- **The import was blocked**, because kotlin-lsp could not decide what to import: `no supported build system found in the project root`, or `more than one build tool found (gradle, maven)`. For the second case, choose one with `--build-tool gradle` (or `build_tool = "gradle"` in `.lsp-client.toml`). kotlin-lsp asks "Which build tool would you like to use?"; `--build-tool` answers by picking the button whose title contains that name, and the server remembers the answer for the workspace. Without it the question is dismissed. Because of that memory, a different `--build-tool` on a later start may not be asked about at all; `session start --wait` and `wait-ready` then print a note that `--build-tool` was not used (to change the choice, use the `buildTools` option or a fresh `indexDir`, see "kotlin-lsp initialization options" below). Only file-level queries (`symbols`, ...) work until the project is imported.

**Queries say so too.** A query still gets its answer, but when the daemon knows the project was not imported (or is still being imported) a warning is printed on stderr after it, because an empty answer then does not mean there is nothing to find. stdout, and `--json`, are unchanged. `lsp-client session status` shows the same under `import:`: `ok`, `running`, `problem` (with the reason), or `n/a` for servers that do not report project imports (rust-analyzer, for example). With `--json` it is an `import` object with `state` and `problems`; while the state is `running`, the problems are those of the import before it. kotlin-lsp announces its own log file at startup. `session status` shows it as `server log:`, a failed-import warning names it, and `lsp-client session log` prints the end of it (`-n 100` for more lines). That is where the cause of a failure is, for example the Gradle build file and line that did not compile; the failed-import warning quotes the cause from there when it finds one: a Kotlin compiler error in a build script (`e: file:…/build.gradle.kts:3:25: …`), else the innermost line of Gradle's `What went wrong`, else the last `Caused by:`, such as `Compose Preview failed for ':app' …` or `SDK location not found. …`. Warnings Gradle continues after, such as `Could not start the FSEvents stream`, are not taken for the cause. The path is only known while the daemon runs; after `session stop`, `session log` falls back to the server's stderr if the server died (see "The server's own output" above).

**Changed a build file?** After a successful import, kotlin-lsp 271.6135.0 imports again by itself within seconds of an edit to a build file (tried on macOS with a dependency added to `build.gradle.kts`). Meanwhile `session status` shows `running`, queries warn, and `session wait-ready` waits for it. The server needs about half a second to notice the edit, and until then `wait-ready` can return at once: in a script, wait a few seconds after the edit before calling it. If the first import failed, it did not notice the fixed build file: restart the daemon with `lsp-client session stop`, then `lsp-client session start --wait`. The older 271.2085.0, tried in a Linux container, never noticed an edit.

kotlin-lsp stores its project model and index in a cache directory under the user's cache folder. To start from a clean import, point it at a directory of your own with `indexDir` (see below) and delete that directory.

Line and column numbers are 1-based.

## Daemon workflow (recommended)

Start a daemon once per workspace. Subsequent calls auto-connect.

```sh
# Start daemon
lsp-client session start --server <binary> --language-id <id> [--root /path/to/project]

# Query (auto-connects to daemon; --root defaults to cwd)
lsp-client query symbols src/Foo.kt
lsp-client query hover src/Foo.kt 42 10

# Check status
lsp-client session status

# Stop
lsp-client session stop
```

**The server's own output.** Without `--verbose`, the daemon writes the language server's stderr to a file next to its session file (under `~/.cache/lsp-client/sessions/`), keeping about the last 1 MiB. `session status` shows the path as `stderr:` (unless the server announces a log file of its own, as kotlin-lsp does), and `lsp-client session log` prints the end of it. When the server fails at startup, `session start` prints its last lines with the error. It also says how the server failed: it exited before answering `initialize` (with its exit status, or the signal that killed it), or it answered `initialize` with an error, which is quoted. A server that refused `initialize` is stopped, and no daemon is left running. The file is removed when the daemon stops normally, and kept when the server died, so `session log` can still show why. With `--verbose` the server's stderr goes to the terminal instead.

## Options

| Flag | Default | Description |
|---|---|---|
| `--root` | cwd | Project root directory |
| `--server` | — | Server binary to launch (required without a running daemon) |
| `--language-id` | — | Language ID for `didOpen` (required without a running daemon) |
| `--timeout` | — | Max time to wait for a response (e.g. `10s`, `2m`) |
| `--host` | `127.0.0.1` | Server host (TCP mode) |
| `--port` | `9999` | Server port (TCP mode) |
| `--no-server-stdio-flag` | — | Don't pass `--stdio` to the server process |
| `--build-tool` | — | Build tool to use when a project has more than one, e.g. `gradle` or `maven`. Only the `kotlin-lsp` profile uses it; other servers ignore it |
| `--json` | — | Emit `{"ok": true, "result": ...}` JSON |
| `--verbose` / `-v` | — | Debug logging to stderr |

## Configuration file

Instead of passing `--server`, `--language-id`, and other flags on every `session start`, you can place a `.lsp-client.toml` in your project root:

```toml
server      = "/path/to/kotlin-language-server"
language_id = "kotlin"
root        = "/path/to/your/project"   # defaults to cwd if omitted
timeout     = "30s"
no_server_stdio_flag = false
build_tool  = "gradle"                  # only needed when a project has both Gradle and Maven files

# Sent to the server as `initializationOptions` in `initialize`, exactly as written.
# Which keys exist depends on the server; see below for kotlin-lsp.
[initialization_options]
indexDir = "/path/to/index"
```

All fields are optional. `lsp-client` walks up from the current directory to find the nearest `.lsp-client.toml`, so placing it at the repo root covers all subdirectories.

With the file in place, starting a session is just:

```sh
lsp-client session start
```

## Server profiles

lsp-client works with any language server. What it does for every server stays at the protocol level. Behaviour that only one server needs (its own custom notifications, its own questions, how its output is tidied up) lives in a *profile* and runs only while that server is in use. Today there is one, `kotlin-lsp`, and every other server never sees it. It does this, and nothing else:

| What | Why |
|---|---|
| Follows `intellij/workspaceImportStatus` and `intellij/workspaceImportState` | kotlin-lsp imports the Gradle/Maven project after startup and reports how it went (undocumented messages). This is what makes `wait-ready` wait for the import and report a failed or blocked one. |
| Answers "Use Gradle / Use Maven / Configure…" from `--build-tool` | kotlin-lsp asks when a folder has both. |
| Takes the `Log file: <path>` log message as the server's log | `session status` and `session log` use it. |
| Shows hover links `command:jetbrains.navigateToLocation?…` as `path:line:col` | A command line can't follow an editor link. |
| Leaves out workspace symbols from the project's own `build/intermediates/` jar | On Android the server lists every declaration twice. |
| Leaves out `FunctionName` warnings on `@Composable` functions | See "Compose projects" below; `query diagnostics --all` shows them. |

The profile is chosen after the server answers `initialize`: from the server's own `serverInfo.name` (kotlin-lsp calls itself "IntelliJ Language Server by JetBrains"), or by name with `--server-profile` / `server_profile` in `.lsp-client.toml`:

| Value | Meaning |
|---|---|
| `auto` (default) | match the server by what it calls itself; no match means `generic` |
| `generic` | turn every profile off |
| `kotlin-lsp` | use that profile even if the server does not identify itself |

`lsp-client session status` shows the profile in use. The code is in `src/servers/`, one module per server.

## Server-specific setup

### kotlin-lsp (Kotlin)

```sh
# macOS (see "Platforms" under Known limitations)
brew install JetBrains/utils/kotlin-lsp
# If macOS blocks it, see "macOS blocks kotlin-lsp" below
# Linux/Windows: download the standalone archive from
# https://github.com/Kotlin/kotlin-lsp/releases, unpack it and put bin/intellij-server
# on PATH as kotlin-lsp

# Recommended: daemon over stdio (starts once, serves all subsequent calls from a warm session).
# The first Gradle import of a project can take a minute or more: give --timeout room.
lsp-client --timeout 10m session start --server kotlin-lsp --language-id kotlin --root /my/project --wait
lsp-client query symbols src/Main.kt

# Direct TCP: attach to a server already running on port 9999 (e.g. started by IntelliJ)
lsp-client --tcp --language-id kotlin --root /my/project query symbols src/Main.kt

# Direct TCP with auto-start: spawn kotlin-lsp over TCP if none is listening
# (only for servers whose profile knows how to start them that way, see "Server profiles")
lsp-client --tcp --server kotlin-lsp --language-id kotlin --root /my/project query symbols src/Main.kt
```

**macOS blocks kotlin-lsp.** kotlin-lsp 271.6135.0 is signed by JetBrains but not notarized by Apple, so macOS may refuse to run a copy installed with Homebrew. In the warning, click **Done**: "Move to Trash" deletes `intellij-server`, and the server then fails to start until it is reinstalled. Allowing it under System Settings → Privacy & Security is not enough, because the bundled Java runtime is blocked next (`library load disallowed by system policy`). If you trust the build, remove the quarantine mark from the package, which turns off macOS's first-run check for those files only. An update may need it again:

```sh
xattr -dr com.apple.quarantine "$(brew --cellar kotlin-lsp)"
```

**kotlin-lsp initialization options.** Put them in an `[initialization_options]` table in `.lsp-client.toml`; they reach the server unchanged as `initializationOptions`. kotlin-lsp does not document them. The names below come from the server's own option class and were tried with 271.6135.0:

| Key | What it is | Tried |
|---|---|---|
| `indexDir` | Directory for the project model and index. A fresh directory means a clean import. | yes: the server created it and imported into it |
| `buildTools` | Map of folder URI to build tool, e.g. `"file:///my/project" = "gradle"`. No slash at the end of the URI, and the tool in lower case | yes: answers the "Gradle or Maven?" question, and overrides a remembered choice. With a slash at the end it is ignored |
| `projects` | Projects to import, e.g. `[{ type = "gradle", path = "/my/project" }]` | yes, with one project: imported without the "Gradle or Maven?" question |
| `defaultSdk` | Path of the JDK to use | partly: accepted and the import succeeded; its effect was not checked |
| `importInspectionProfile` | `true` makes the server follow `.idea/inspectionProfiles/` in the project | yes: a profile that turns `FunctionName` off removed that warning |

```toml
[initialization_options]
indexDir = "/home/me/.cache/lsp-client/my-project"
```

### sourcekit-lsp (Swift)

sourcekit-lsp communicates over stdio and starts fresh per invocation, so the daemon is strongly recommended to avoid paying the startup cost on every call.

```sh
# sourcekit-lsp uses stdio by default — don't pass --stdio to the process
lsp-client session start --server sourcekit-lsp --no-server-stdio-flag --language-id swift --root /my/project
lsp-client query symbols Sources/App.swift
lsp-client --timeout 15s query hover Sources/App.swift 10 5
```

### rust-analyzer

```sh
lsp-client session start --server rust-analyzer --no-server-stdio-flag --language-id rust --root /my/project
lsp-client query diagnostics src/main.rs
```

## Testing

The integration tests run against a small fixture Rust project using rust-analyzer, which rustup installs with the toolchain that `rust-toolchain.toml` pins. Run them with:

```sh
cargo test --test integration
```

Each run stops any daemon left for the fixture project, starts a fresh one and warms it up; the tests share it, in parallel. The daemon shuts itself down after 5 minutes of inactivity.

`tests/kotlin_lsp.rs` tests kotlin-lsp's project import handling (a folder without a build file, a folder with both Gradle and Maven files, and `--build-tool`) on tiny projects it creates in a temp directory. It needs `kotlin-lsp` on `PATH` and network access for Gradle, and is skipped with a note when kotlin-lsp is missing:

```sh
cargo test --test kotlin_lsp -- --nocapture --test-threads=1
```

## How it works

Query commands auto-detect a running daemon for the project root. If a daemon is running, the client connects to it over a Unix socket — no flags needed. The daemon starts the language server once over stdio, pays the startup and indexing cost once, then serves all subsequent calls from the warm session.

Pass `--tcp` to bypass the daemon entirely and connect directly to a TCP language server (e.g. kotlin-lsp on port 9999). This is useful when a server is already running — for example, started by an IDE — and you want to share it. Add `--server <binary>` to auto-start the server if none is listening. Starting the server needs to know which flags make it listen on a port, which differs between servers, so it only works for servers whose profile knows them (today kotlin-lsp, recognised by `--server-profile kotlin-lsp` or by its binary name). For any other server, start it yourself and use `--tcp` to connect, or leave `--tcp` out.

## Known limitations

**Platforms:** the test suites pass on Linux x64 and on macOS arm64, with rust-analyzer and with kotlin-lsp (271.6135.0 on macOS). The `brew install JetBrains/utils/kotlin-lsp` line above has not been checked on a clean machine, and macOS x64 has not been tried. kotlin-lsp builds expire: an old one exits at startup with `This build of kotlin-server has expired`, and the fix is to install a newer one. Windows has no daemon mode, because the CLI talks to the daemon over a Unix domain socket: `session start` says so and fails. Use direct TCP mode (`--tcp`) there, against a server you start yourself. That has been tried under Wine with a fake server (hover, definition and rename), not on Windows itself or with a real language server; CI only checks that the Windows build compiles. Tracked in [#35](https://github.com/johannilsson/lsp-client/issues/35).

**Maven projects (kotlin-lsp):** with kotlin-lsp 271.6135.0 on macOS arm64, importing a small test project with Maven failed with `Failed to install the Maven import plugin`. The folder had both Gradle and Maven files, and Maven was chosen with `--build-tool maven` or the `buildTools` option; a Maven-only project has not been tried. The cause is not known: `mvn` was not installed, and the server log warned that Maven ran on the server's own Java 25 and suggested setting `java-home`. Neither installing Maven nor setting `java-home` has been tried. The older 271.2085.0 did import a project with `--build-tool maven` on Linux.

**Android projects (kotlin-lsp):** Android Gradle Plugin support in kotlin-lsp is experimental. Tested with kotlin-lsp 271.2085.0 on an AGP 9.5 / Gradle 9.8 app that uses a JVM-only `includeBuild`: once the Gradle sync succeeds, hover, definition, references, workspace symbols and diagnostics work, including across the included build and into library jars. Things to watch for:

- **The whole sync can fail on a variant you don't use** (tracked in [#21](https://github.com/johannilsson/lsp-client/issues/21), reported to JetBrains as [LSP-3003](https://youtrack.jetbrains.com/issue/LSP-3003)). kotlin-lsp builds a model for every variant, including `release` ([Kotlin/kotlin-lsp#291](https://github.com/Kotlin/kotlin-lsp/issues/291)). With AGP 9's Compose Preview support, the `release` variant fails because AGP disables its unit tests by default, and one failing task leaves the whole workspace without a model ([Kotlin/kotlin-lsp#283](https://github.com/Kotlin/kotlin-lsp/issues/283)). The project then gets no model at all: only `symbols` works, and diagnostics would come back silently empty. `session start --wait` and `session wait-ready` report this with exit code 3 and a warning. The server log has the cause (`Gradle sync failed`, and above it a line starting `Compose Preview failed for`); its path is printed at startup with `--verbose`. One workaround is to turn on host tests for `release` in `app/build.gradle.kts`:

  ```kotlin
  androidComponents {
      beforeVariants(selector().withBuildType("release")) {
          (it as com.android.build.api.variant.HasHostTestsBuilder)
              .hostTests[com.android.build.api.variant.HostTestBuilder.UNIT_TEST_TYPE]?.enable = true
      }
  }
  ```

- **`BuildConfig` and other generated sources.** With kotlin-lsp 271.6135.0 the import generated `BuildConfig` on a fresh clone, and it resolved. 271.2085.0 did not, and other generated sources were not checked. If one shows up as an `Unresolved reference`, run the task that generates it (for example `./gradlew :app:generateDebugBuildConfig`) or a build, then restart the daemon. `query diagnostics` prints a note saying so when it sees `BuildConfig` or `R` unresolved.
- Use AGP 9 / Gradle 9: older combinations can import with empty source roots ([#241](https://github.com/Kotlin/kotlin-lsp/issues/241)).

**Compose projects (kotlin-lsp):** `@Composable` function names are not reported as warnings. Compose names UI functions in UpperCase on purpose, and Android Studio does not warn about it, but kotlin-lsp reports `Function name 'Foo' should start with a lowercase letter` (inspection `FunctionName`) for every one. In text output, `query diagnostics` and `query context` leave out `FunctionName` diagnostics when the function is annotated `@Composable`. This also covers the qualified `@androidx.compose.runtime.Composable` and annotations spread over several lines; it does not match `@ComposableTarget` and similar. Naming warnings on other functions are still shown. Pass `--all` to `query diagnostics` to see everything the server reported. `--json` always returns the server's answer unfiltered. This is part of the `kotlin-lsp` profile: another server's diagnostics are always shown.

## Alternatives

- [valentjn/lsp-cli](https://github.com/valentjn/lsp-cli) — Java/Kotlin, broad LSP command coverage
- [lsp-client/lsp-cli](https://github.com/lsp-client/lsp-client) — Python, designed for AI agents
- [eli0shin/cli-lsp-client](https://github.com/eli0shin/cli-lsp-client) — TypeScript, daemon-based, multi-language
