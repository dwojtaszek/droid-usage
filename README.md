# droid-usage

![droid-usage running against sample data](docs/demo.gif)

`droid-usage` prints a usage report for 14 coding agents using local logs and saved usage summaries.

- **Droid**, Factory's CLI (`~/.factory/sessions`)
- **OpenCode** (`~/.local/share/opencode/opencode.db`)
- **Codex CLI** (`~/.codex/sessions` and `~/.codex/archived_sessions`)
- **Pi** (`~/.pi/agent/sessions`)
- **agy**, the Antigravity CLI (`~/.gemini/antigravity-cli`)
- **Cursor Agent**, Cursor's CLI (`~/.cursor/chats`)
- **Grok Build** (`~/.grok/sessions`)
- **Claude Code** (`~/.claude/projects`)
- **Gemini CLI** (`~/.gemini/tmp/*/chats`)
- **Hermes** (`~/.hermes/state.db`)
- **Kiro** (`~/.kiro/sessions`)
- **Roo Code** (VS Code task history under `~/.config/Code/User/globalStorage/rooveterinaryinc.roo-cline/tasks`)
- **Antigravity desktop** (`~/.gemini/antigravity/brain`, readable transcripts only)
- **Amp** (saved summaries from the signed-in Amp CLI)

The report shows totals by source, a weekly trend, cost and tokens per model, and the top projects. The demo above runs `droid-usage --offline` on the anonymized fixtures in `tests/golden/home`.

## Run

```sh
cargo build --release
target/release/droid-usage            # refreshes saved prices if they are over 24 hours old
target/release/droid-usage --offline  # uses the saved prices only, no network
target/release/droid-usage --since 2026-11-01  # counts only sessions started on or after that UTC date
```

Saved price and multiplier snapshots live in `~/.local/share/droid-usage/`. A refresh downloads two public files and nothing else:

- Multipliers: `https://docs.factory.com/models.md`
- List prices: `https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json`

Use `droid-usage --offline --coverage` for the recorded and estimated USD subtotals, free and recorded-zero tokens, and remaining unpriced tokens. Recorded amounts can include provider estimates. Subscription invoices and savings cannot be inferred from these totals.

Run `droid-usage --sync-amp` to query the authenticated Amp CLI for thread summaries including archived threads. Only this option runs Amp. It cannot be combined with `--offline`. The cache at `~/.local/share/droid-usage/amp.json` contains IDs and usage metadata. A failed request stops the sync and keeps completed results. Unchanged threads use the cache. Amp dates reflect last update. Only total tokens are available and are included in the weekly input column as labeled. Display credits exclude direct provider billing and are shown separately from USD. Kiro credits are also separate.

## How cost is estimated

- **Droid** sessions use the list price from the LiteLLM table, times the multiplier on Factory's models page.
- **OpenCode** and **agy** sessions use the cost recorded in the session when there is one. Otherwise they use the LiteLLM price.
- **Codex CLI** uses changes in cumulative counters by model. A fork drops matching initial counts from its identified parent. Cached input is counted separately and output includes reasoning.
- **Pi** reads parent and nested sessions. Where a tool result reconciles to its child records, the matching file contributes only additional usage. Positive recorded costs take precedence over estimates.
- **Gemini CLI** combines chat segments by session ID and skips repeated message IDs. Thoughts count as output and cached tokens are separated from input.
- **Hermes** uses actual USD charges where available. **Roo** uses task summaries. **Kiro** reads turn metadata. **Antigravity** uses explicit model IDs on turns when available.
- **Cursor Agent** CLI sessions are read from `~/.cursor/chats` (skipping child subagent stores). A session that switches models uses its latest model. Cursor Agent CLI does not store local token counts or costs, so sessions are counted with `0` usage and `-` cost.
- **Grok Build** sessions are read from `~/.grok/sessions`. A session uses `current_model_id` and `git_root_dir` from `summary.json`, plus per-turn token usage and recorded `costUsdTicks` from sibling `updates.jsonl` when present. Only missing turns are estimated.
- **Claude Code** sessions are read from `~/.claude/projects`. Token counts are summed from assistant `usage`, and the recorded `cost-state` total is used when present. Without a recorded session charge, assistant messages are priced by model.
- A session with an unknown model counts toward tokens but not cost. The report says how many sessions this affects.

## Development

```sh
cargo test
```

## Security

To report a vulnerability, see [SECURITY.md](SECURITY.md).

## License

MIT. See [LICENSE](LICENSE).
