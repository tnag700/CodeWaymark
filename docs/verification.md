# Verification for 3.0.0-alpha.13.2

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
