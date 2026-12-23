# CodeWaymark

**CodeWaymark is a local MCP server for tracing how code makes decisions.** Start with a question, a symbol, or a changed file. Follow the call sites, inspect conditions and state changes, and open the source behind each result.

[Руководство на русском](docs/README.ru.md) · [Verification and limits](docs/verification.md) · [Search vocabulary](docs/terminology-sources.md) · [История наблюдений](docs/observations.md)

**3.0.0-alpha.16** can explain a C# early return or throw before a loop. The server checks whether any normal path through the loop reaches the same action. It keeps an explicit gap if a back edge can reach that action or if cleanup is unknown. See the [stage 16 checks](docs/verification.md#stage-16) and the [plan for stages 16–18](docs/plan-16-18.md).

**3.0.0-alpha.14** adds a local observation journal. A verified debugger stop at a standalone return can be revisited after restart. Each result distinguishes the position reached, the test outcome, broker acknowledgment and storage evidence. Redis Streams experiments can also correlate DAP events with OTLP links.

The [stage 15 delivery experiment](docs/verification.md#stage-15) runs two Redis Streams consumers against PostgreSQL. It checks which changes survive a crash and when a repeated delivery can change data twice. The fixture runs separately from the server.

## Try a question

Suppose a project contains this Python function in `retry.py`.

```python
def can_retry(attempts, limit):
    if attempts >= limit:
        return False
    return True
```

Call `get_context` with these arguments, replacing the project path with an absolute path on your machine.

```json
{
  "project_path": "/work/example",
  "task": "can_retry attempts >= limit",
  "search_mode": "bilingual",
  "wait_for_index": true
}
```

Look for `retry.py`, the guard `attempts >= limit`, and the return value `False`. For a flow card, call `build_flow` with the same project root.

```json
{
  "project_path": "/work/example",
  "file": "retry.py",
  "symbol": "can_retry",
  "include_outcomes": true,
  "behavior_version": 2
}
```

Search can return candidates even when the evidence is insufficient. In `deep` mode, a supported ordered rule describes the source. A control dependency requires `control.status = "ok"` and a `control_dependency_id`. To establish what happened during a particular execution, compare the source with a trace or test observation from the same revision.

## Build from source

Use a recent stable Rust toolchain with edition 2024 support, Cargo and a C/C++ build toolchain. On Windows, use the MSVC toolchain and Windows SDK. The main executable includes the browser UI.

```sh
git clone https://github.com/tnag700/CodeWaymark.git
cd CodeWaymark
cargo build --release --locked
```

For the additional language providers, run the steps you need from this checkout.

| Provider | Setup |
| --- | --- |
| C# and Razor | Install the .NET 10 SDK and run `dotnet build adapters/roslyn/CodeWaymark.Roslyn.csproj -c Release`. |
| TypeScript and JavaScript | Install Node.js and npm, then run `npm ci --ignore-scripts`. |
| Rust navigation | Make `cargo`, `rustc` and `rust-analyzer` available to the server. With rustup, run `rustup component add rust-analyzer rust-src`. |

Keep the source checkout in place. The build records its absolute path for locating the adapters. If you move the checkout, rebuild the executable. Install the locked TypeScript dependency locally to avoid falling back to an ambient installation.

Use trusted absolute paths for overrides. `CODEWAYMARK_ROSLYN` selects the DLL, `CODEWAYMARK_NODE` the Node executable, `CODEWAYMARK_TYPESCRIPT` the TypeScript package and `CODEWAYMARK_RUST_ANALYZER` the analyzer executable. If the MCP host cannot see Cargo, set `CODEWAYMARK_TOOLCHAIN` to the directory containing Cargo and rustc **when building**.

Tree-sitter covers Python, Rust, Go, Java, JavaScript, TypeScript, C#, C, C++ and PHP. Call resolution, outcome analysis and semantic navigation differ by language. Check provider status and reported gaps.

## Connect a client

Launch the release executable without arguments for MCP over stdio. For Codex, add the following entry to `config.toml`, adjusting the absolute path. On Windows the executable ends in `.exe`. Restart the client and check that `tools/list` includes `get_context` with `search_mode`.

```toml
[mcp_servers.codewaymark]
command = '/work/CodeWaymark/target/release/codewaymark-mcp'
```

To explore the same tools in a local browser, run the following command and open the URL printed by the server. The UI is in Russian. Keep the loopback URL private.

```sh
./target/release/codewaymark-mcp --web /work/example
```

## Choose a tool

| Question | MCP tools |
| --- | --- |
| Where does this feature start? | `get_feature`, `get_architecture`, `discover_flows` |
| Which code handles this condition or value? | `get_context`, `navigate` |
| Which calls lead to a write, return, throw or asynchronous operation? | `trace_flow`, `build_flow`, `analyze_async` |
| Which callers or documented flows might an edit affect? | `analyze_changes`, `audit_flows` |
| What did an existing report or execution observe? | `inspect_sarif`, `inspect_coverage`, `inspect_trace` |
| Which runs reached a return site in this or an earlier claim version? | `observation_history` |
| How can I download a separate snapshot of a public Git revision? | `import_repository` |

## Data and trust

With `behavior_version=2`, `build_flow` imports normalized return-site observations from a trusted local test export. Omit `observations` to reuse compatible facts for the same saved scenario. Matching checks the claim ID, claim version, source, project and selected build. A conflicting event produces a gap. The journal records a debugger stop separately from the result reported by the test runner.

Call `observation_history` with `project_path` and an optional `claim_id` for a 64-row page across versions. Use `next_offset` as `offset` to continue. Records expire after 30 days. Explicit `operation="prune"` removes expired records. **`operation="clear"` deletes the selected history**, including all claims in that project if no filter is given. The database is `.codewaymark/observations.db`. Original exports remain under the user's control.

Use one consistent, fully resolved absolute path for each trusted project. CodeWaymark watches indexed sources and writes a local SQLite index, Markdown and JSON under `.codewaymark/` in each project. Add this directory to the project's ignore file before committing. Generated material can contain source excerpts. A new index is built on first use. The SQLite format identifier stays at `0x47573130` for compatibility. Existing indexes under older names are left untouched. Previously exported observation files remain readable.

The optional import tool downloads a public HTTPS Git revision into a separate snapshot. Invoke it only when you intend to fetch a repository. Snapshots persist under `~/.codewaymark/repositories/` by default. To choose another location, set `CODEWAYMARK_REPOSITORIES` to an absolute directory.

**Imported projects require the same trust as local projects.** The snapshot directory provides no process sandbox. Language providers run locally and may read project-specific toolchain configuration. Run the server and its providers in a disposable sandbox before analyzing unfamiliar repositories. MCP results are returned to the calling client, so its data sharing settings apply.

## Development

Use [the verification guide](docs/verification.md) for focused checks and live workloads. The public repository starts with the source snapshot for `3.0.0-alpha.13.2`. Historic benchmark revisions referenced by experiments may require additional local Git archives.
