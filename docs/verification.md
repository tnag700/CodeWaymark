# Verification

## Stage 16

See the [early exit walkthrough](loops.md) and [per-exit comparison](measurements-loops36.csv). Build the [release server and Roslyn adapter](../README.md#build-from-source) first. Use PowerShell, Python 3.11+, .NET 10 and Git. The [external source pins](#checks-against-external-sources) apply to the 97 rules. The control replay also needs QwenShoggoth objects `fceb8ee397c0bf8beb7d45823539c52296b85a4f` and `60ff791157f847af8e8b0443432c680f171b4797`. All three replays launch the selected executable over stdio on disposable projects.

```powershell
$server = (Resolve-Path target/release/codewaymark-mcp.exe).Path
cargo fmt --all -- --check
cargo clippy --release --locked --all-targets --all-features -- -D warnings
cargo test --release --locked --bin codewaymark-mcp -- control::dependence:: semantic32_ semantics32_ search33_ --include-ignored --test-threads=1
python -B -X utf8 experiments/test_adapter32.py
python -B -X utf8 -m unittest discover -s experiments -p 'test_control32.py' -v
python -B -X utf8 experiments/verify_control32.py $server ../QwenShoggoth --output target/control36.json
python -B -X utf8 experiments/verify_rules32.py $server ../QwenShoggoth ../corpus/rules --search --output target/rules36.json
python -B -X utf8 -W error::ResourceWarning experiments/verify_loops36.py $server --output target/loops36.json --rules-report target/rules36.json
```

The loop fixture selects each action by line and UTF-16 column. It checks the source hash, Roslyn diagnostics, paged rows, active JSON and Markdown. A negative case must be incomplete and carry neither branches nor a proof ID. The 97-rule replay additionally checks earlier guards, branch polarity, location and equality of proof IDs between `build_flow` and `get_context` in deep mode. The search prompt includes the symbol and first guard. A supported rule alone does not establish a control dependency.

Pass `--rules-report` to compare each project, symbol, line, action, result or refusal reason, search rank and search status against the checked-in alpha.16 CSV. The report must come from a successful `--search` run. Omit this option to exercise just the 15 loop cases without external repositories.

### Local Windows results

The release executable at `fb181f8` had SHA-256 `4d26e98a8a70d3f759027cf5641a6c8633b96ffcad78633aba8116099878b17c`. The control replay used Roslyn 5.9.0.0. These measurements include overlapping runs and do not establish CI or production performance.

| Check | Result | Seconds |
|---|---|---:|
| Formatting and Clippy | Passed with warnings denied | 15.994 |
| Selected Rust tests | 53 passed, 599 filtered out | 5.26 excluding build |
| Roslyn protocol and Python measurement tests | 18 and 5 passed | 1.389 and 0.102 |
| Loop cases and per-exit comparison | 9 proofs, 6 expected gaps, 97 matching rows | 5.707 |
| Reopen an isolated copy of the original CountOccurrences body | Old gap, refreshed proof, stable ID across two alpha.16 processes | 9.648 |
| Membership and queue replay | 640 C# and 640 Python executions, zero differences. Two RestoreSessions snapshots passed inversion, save and undo. | 62.185 |
| Pinned static rules and deep search | 64 proofs including all 45 previous proofs. 33 gaps. 96 first places and 95 supported rules. | 190.177 |

The two RestoreSessions methods had no binding errors. Their partial compilations reported 168 and 236 errors elsewhere. Only the small queue programs were executed. The rule replay inspects source and does not run the 97 methods. In the 21 former loop gaps, 19 proofs were added. Two QwenShoggoth cases remain open, an implicit throw in `Doc` and lock cleanup in `RestoreSessions`.

## Stage 15

The [delivery guide in Russian](delivery.md) describes the failure points, time measurements and limits. [Recorded results](measurements-delivery35.json) cover one local run at `34301339a13b9843d9901ff8fb894b8d563f9fe9` with the unchanged 3.0.0-alpha.14 server.

Use the repository root, PowerShell, Python 3.14 and Docker with Linux containers. Build the release server first. Have trusted local images for `postgres:18` and Redis 8 with `redis-cli`. The commands below use the exact local Redis image ID from this test. Substitute your own local ID if necessary. The driver starts two disposable PostgreSQL instances and one Redis instance with ephemeral loopback ports. It restarts only the sender database container and removes its test containers and anonymous volumes on exit.

```powershell
python -m venv target/delivery-venv
$py = (Resolve-Path target/delivery-venv/Scripts/python.exe).Path
& $py -m pip install 'psycopg[binary]==3.3.10' 'redis==7.4.1'
$env:CODEWAYMARK_MCP = (Resolve-Path target/release/codewaymark-mcp.exe).Path
$pg = docker image inspect --format '{{.Id}}' postgres:18
$redis = 'sha256:d5ac52db24d4e70566fe9944f22cf5bdc2bc739b05c0f426335161ea6c23f3b3'
& $py -B -X utf8 -W error::ResourceWarning -m unittest discover -s experiments -p 'test_*35.py' -v
$run = "target/delivery-$([guid]::NewGuid().ToString('N'))"
& $py -B -X utf8 experiments/verify_delivery35.py $env:CODEWAYMARK_MCP $pg $redis --project $run --output "$run.json"
```

The last command runs the SQL fixture checks as well as the end-to-end replay. Omit `--project` for a temporary MCP copy. Use the report only after exit code zero. A timeout fails the experiment with an unknown outcome. No user database or existing consumer group is required.

### Results on Windows

The 23 focused Python tests passed in 13.534 seconds with no skips. Two live runs with PostgreSQL 18.4 and Redis 8.10.2 took 53.043 and 44.680 seconds including setup, cleanup and stdio inspection. The first overlapped other checks. A third run using the exact Git blobs took 44.641 seconds. All counts matched. The recorded working copy had CRLF endings in `catalog30.py` and `redis30.py`. The Git copy uses LF, so its seven-file fingerprint differs. Always use the revision from the matching run.

| Check | Result |
|---|---|
| Shared sender database, separate receiver | 11 publications, 15 deliveries, 15 handler starts, 8 accepted operations, 9 relay attempts. Each side recorded exactly 8 effects. One conflicting payload rejected per side. Zero pending and zero lag. |
| Recovery within 120 seconds | Worker killed before and after commit, dropped ACK packet, discarded ACK response, PostgreSQL restart and repeated outbox delivery. The longest recovery after readiness took 1.965 seconds. SQL restart readiness took 0.888, 1.288 and 1.256 seconds separately. A deliberately blocked query was cancelled after about one second. |
| Negative controls, effects per key | Separate sender databases gave 2 sender effects and 1 receiver effect. Expired keys still suppressed repeats until deleted. Removing the sender key gave 2 and 1. Removing the receiver key as well gave 2 and 2. |
| Live MCP including controls | 34 OTLP spans from 15 sends, 15 initial reads and 4 claims. All 19 directed links and locations matched. The wrong revision was rejected. A second connected MCP reader returned 53 rows and matched all 34 sites to current source cards with `compare_static`. |

These are controlled fault injections. The driver drops a serialized ACK locally or kills the reader before it reads the broker response. It replays one pending outbox row at a time. PostgreSQL commits are checked by fresh SQL reads. The OTLP export measures Redis call sites and links only. The driver does not test a production relay, power loss, a network partition or an OpenTelemetry collector.

## Stage 14

The [observation guide](observations.md) covers the journal, scope of each measurement and the Redis attempt identifier. Run the following commands in PowerShell after building the release server and Roslyn adapter. Use Python 3.11+ with debugpy installed. The .NET replays require Windows, .NET 10, a local netcoredbg installation and the corresponding test dependencies. R07 expects a local QwenShoggoth Git checkout with revision `fceb8ee397c0bf8beb7d45823539c52296b85a4f` and its packages in the NuGet cache. Redis requires a running Docker engine and the full SHA-256 ID of an existing local Redis image.

```powershell
$server = (Resolve-Path target/release/codewaymark-mcp.exe).Path
$debuggerPath = 'D:\tools\netcoredbg\netcoredbg.exe'
$redisImage = docker image inspect --format '{{.Id}}' redis
cargo test --release --locked --bin codewaymark-mcp -- flows::documents:: flows::observed:: report::tests::
cargo test --release --locked --test context -- semantics31_ lifecycle30 rule30_document language30_rule codewaymark_ inspect_trace published_scenarios --include-ignored --test-threads=1
python -B experiments/verify_history34.py $server --output target/history34.json
python -B experiments/verify_dap30.py $server
python -B experiments/test_r07_34.py
python -B experiments/verify_r07_34.py $server ../QwenShoggoth $debuggerPath --output target/r07-34.json
python -B experiments/verify_redis34.py $server $debuggerPath $redisImage --output target/redis-34.json
python -B experiments/verify_dap_net30.py $server $debuggerPath
python -B experiments/verify_dap_stream30.py $server $debuggerPath $redisImage
```

The test fixtures launch the debugger and run the test processes. The MCP server receives their exported evidence. The R07 test driver calls the same method as xUnit in a separate process. Its module, PID, binary, PDB and source checks happen in the driver and verifier. The server independently checks the export against the selected project, frame metadata and local source.

### Results for 3.0.0-alpha.14

These are local Windows measurements. Some checks ran concurrently. The elapsed times describe one run. Rust timings exclude compilation. On alpha.13.2, importing two runs, restarting, deleting the export and requesting the same flow again left **zero** observations on the rebuilt page. The new server retained both.

| Check | Result | Seconds |
| --- | --- | ---: |
| Focused Rust tests | 79 passed, including rollback of an uncommitted batch, simultaneous reading, conflicts, the 30-day cutoff and copied databases | 10.01 |
| MCP integration tests | 11 passed, including document refresh, stale cursors and restart recovery | 25.80 |
| Two clients and debugpy | Import, restart, rebuild without export, repeat import, edit guard, submit old export produced 2, 2, 2, 2, 0, 0 current hits. Two older records remained until explicit cleanup. A separate set of 65 synthetic events split into pages of 64 and 1. Clearing one claim removed 33 and retained 32. | 18.69 |
| Both Python document formats | Both excluded invalid stops. Only v2 restored the verified runs. Clearing history restored the static document. | 22.63 |
| R07 under xUnit and netcoredbg | Both passed. Stops at 2809 twice, 2810 and 2815. PDB, selected process, cancellation, project and build checks passed. No return value was inferred. | 55.44 |
| Redis Streams with OTLP and DAP | Two readers in one group. Six deliveries, 12 spans, 12 frames, six links, zero pending. Dropping one link left five confirmations. Removing all OTLP spans while keeping DAP tags left zero. | 12.84 |
| Existing .NET DAP replay | Four processes, 12 stops, Roslyn and Tree-sitter fallback. Rejected foreign projects. | 94.64 |
| Existing Redis replay without OTLP | Six deliveries with Roslyn, six explicit gaps with Tree-sitter alone. | 33.19 |
| [97 rule locations](rules-3.0-alpha10.csv) | All 97 appeared in the candidates, 96 ranked first, 95 had a supported static answer. The control analysis verified 45 dependencies and reported 52 gaps. Each record matched alpha.13.2 after excluding query timing. | 142.80 |
| Chrome | Graph, list, incomplete decisions, legacy fallback, Markdown and option state passed. | 11.51 |

Formatting, Clippy with warnings denied and the four R07 verifier tests passed. A fresh Codex app-server listed 15 tools, including `observation_history`. The installed server answered the README queries and resolved the Rust definition across files.

Windows reported a nonempty snapshot directory after the pagination check. The cleanup helper now retries errors 32 and 145 up to six times. Both cleanup tests passed (`python -B experiments/test_snapshot30.py CleanupTests`). Two consecutive history replays completed on the installed server, including cleanup.

The R07 debugger failed at `configurationDone` with a custom temporary directory under the checkout. The successful run used the normal Windows temporary directory. Each Redis replay used a fresh group and first deliveries. The broker receipt does not measure a database commit. The 97-rule check compares static answers with pinned sources. It does not execute those 97 methods.

## Launch checks for 3.0.0-alpha.13.2

The launch checks used a Windows release build, real MCP processes over stdio and disposable project directories. They exercised the new server identity, isolated storage, the language adapters, bilingual search, the browser UI and reopening an index. The figures below describe local runs. They do not measure execution of the analyzed applications or CI coverage.

## Run without external repositories

Build the [server and adapters](../README.md#build-from-source) first. Use Git and Python 3.11 or newer. Run the scripts from the checkout root by file path so that Python can load sibling modules. Replace the binary path with the `.exe` path on Windows. The commands below write results under the ignored `target/` directory.

```sh
cargo fmt --all -- --check
cargo clippy --release --locked --all-targets --all-features -- -D warnings
cargo test --release --locked --test context -- codewaymark_ get_context_tracks_edits web_is_bound restart_serves_saved trace_rust_receiver catalog30 navigation30_ semantics31_ published_scenarios async_graph --include-ignored --test-threads=1
node --test web/app.test.cjs web/context.test.cjs web/import.test.cjs
python -B experiments/verify_owner33.py target/release/codewaymark-mcp --output target/owner.json
python -B experiments/verify_workday33.py target/release/codewaymark-mcp --output target/workday.json
```

The navigation checks include an opt-in real rust-analyzer test. Ensure the process can find Cargo, rustc and rust-analyzer. The workday replay uses two clients and exercises caller removal and restoration, ambiguous matches, saves, invalid edits and undo. The owner replay checks callback and word evidence.

For the browser replay, install Playwright separately and make Chrome available. The script starts a loopback server and a disposable Python project. It checks the page title, graph, list, incomplete decisions, version selection and Markdown. Set `CODEWAYMARK_PLAYWRIGHT` to an absolute Playwright module path if it is outside normal Node resolution.

```sh
npm install --no-save --package-lock=false --ignore-scripts playwright
node experiments/verify_web31.cjs target/release/codewaymark-mcp
```

## Checks against external sources

The following commands require local Git clones with the pinned revisions available. The scripts use isolated exports. Provide a directory containing clones named `click`, `requests` and `werkzeug` for the questions, and a second directory with `semver` and `Humanizer` for the rules. Provide the QwenShoggoth checkout separately. Example paths below are relative to the CodeWaymark root.

```sh
python -B experiments/verify_search33.py target/release/codewaymark-mcp --new ../corpus/python --output target/questions.json
python -B experiments/verify_rules32.py target/release/codewaymark-mcp ../QwenShoggoth ../corpus/rules --search --output target/rules.json
python -B experiments/verify_callbacks33.py target/release/codewaymark-mcp ../QwenShoggoth --output target/callbacks.json
python -B experiments/verify_identifiers33.py target/release/codewaymark-mcp ../QwenShoggoth --output target/identifiers.json
```

| Input | Revision or source of the pin |
| --- | --- |
| [Click](https://github.com/pallets/click), [Requests](https://github.com/psf/requests), [Werkzeug](https://github.com/pallets/werkzeug) | [75 fixed questions](questions-3.0-alpha13.csv) |
| [QwenShoggoth](https://github.com/Krokozor/QwenShoggoth) | `ec01a8d404781066d5c8a7c17868739f439a6279` for the rules and `602a49242ce2f4eed4090ceb7da4bd50db97949d` for callbacks and renaming |
| [semver](https://github.com/dtolnay/semver) | `9e60e4c214ce1d6df47e0db031eb5bf9453789d4` |
| [Humanizer](https://github.com/Humanizr/Humanizer) | `d64c128aa261eeaf5af964964ff3b90df13667ad` |

The older `verify_search33.py --regression` comparison additionally requires `--rust-repo` pointing to an archive that contains commit `6332c717aba8d2b62fa07b33b9665eaccbb0c546`. This public snapshot omits that history. The checked-in [baseline](measurements-3.0-search-baseline.json) stores historical ranks. Replaying a historical executable is optional.

## Observations

| Workload | Observed result |
| --- | --- |
| [97 rule locations](rules-3.0-alpha10.csv), given the symbol and first guard | All 97 appeared in the candidates. 96 ranked first. 95 received a supported static answer and two were ambiguous. |
| Control dependencies for the same 97 rules | 45 verified dependencies. 52 explicit gaps, including 21 nested loops, 8 unproved terminations, 8 unsupported language cases, 7 exceptions, 4 finally blocks and 4 binding errors. |
| 60 positive questions in bilingual mode | 34 expected rules appeared in the top five, 31 ranked first, 23 were returned as supported and 37 were declined. No incorrect supported answers in this set. |
| 15 questions requiring external evidence | All 15 were declined. |
| C# background work | Both callback sites, the three-call path to `ProcessJobAsync` and eight state writes in `Retry` and `CompleteStep` were checked on cold start and after restart. |
| Historical comparisons | 15 of 19 expected explanations ranked first. 20 of 54 expected fragments appeared in the top five. |

The symbol-and-guard queries check agreement with `build_flow`. The 75 natural-language questions measure discovery with less information. These are different workloads. Neither one estimates accuracy on arbitrary projects.

## Scope of the test run

Focused checks included 206 Rust unit tests, 24 MCP integration cases, 40 web tests, 56 Python checks and 26 adapter checks. The first Rust navigation run lacked the analyzer executable. A repeat reached its timeout under concurrent load. A separate run succeeded, and a release build with the local toolchain path resolved a call across two Rust files without shell setup. All 24 integration cases passed together on the final run.

The local integration run took 43 seconds and the Chrome check took 4 seconds. The 97-rule replay took 138 seconds, the 75-question replay took 10 seconds, and the callback replay took 18 seconds. The callback check issued 32 queries on a fresh index and repeated them after restart. A new Codex app-server process listed all 14 tools and exposed `search_mode` on `get_context`.

The optional experiments for debugger and broker failures have separate dependencies such as debugpy, Docker, Redis, nats-py and pika. Their VM harness generates disposable credentials in `experiments/vm30.py`. Those workloads were outside this launch check. Use isolated test infrastructure for them. The repository does not ship a provisioned broker environment or pinned versions of those optional clients.
