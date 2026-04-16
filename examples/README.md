# Examples

## `demo-signals.jsonl`

A single synthetic signal produced by `smartsniffer demo`, useful as a reference
record for anyone inspecting the `signals.jsonl` schema or pointing the live
[signal viewer](https://alsk1992.github.io/smartsniffer) at something to render.

Regenerate locally with:

```bash
cargo run --release -- --config config.toml.example demo \
  --signals examples/demo-signals.jsonl \
  --db /tmp/demo-run.db
```

Expected output: tier `Very Strong`, score `15.98`, size multiplier `2.0×`,
final amount `20_000_000` base units. See `src/demo.rs` for the synthetic
trade construction and weight table.
