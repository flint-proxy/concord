## Tunables

`Flint` is `oviron/flint` at `fe16249`, whose core this program stands in for: a value Flint's own core has is taken
from it, as the two answer one supervisor.

| Item | Value | Basis | Citation or derivation |
|---|---|---|---|
| `flint::REQUEST_LIMIT` | 1 MiB | O | What a one-shot request may hold, as Flint's core reads it (Flint `cmd/flint-core/main.go:59`). |
| `flint::RUNTIME_SHUTDOWN` | 500 ms | O | Flint kills a core 5 s after it closed its input (Flint `internal/helper/supervisor.go:905`). `flint::core::SHUTDOWN` takes 3 s of them, and this bounds what blocking threads add, so the core exits by itself with a second to spare on a loaded host. |
| `flint::core::LISTED` | 300 | O | The most connections an answer carries (Flint `internal/helper/protocol.go:87`). |
| `flint::core::SHUTDOWN` | 3 s | O | Part of the 5 s Flint waits (Flint `internal/helper/supervisor.go:905`). The TUN and its routes go before the wait for background tasks, which alone may take 5 s (`crates/engine/src/engine.rs:239`), so what a cut leaves undone is in this process and ends with it. |
| `flint::crash::FILE_LIMIT` | 1 MiB | O | Where Flint's programs start their crash file anew (Flint `internal/telemetry/crash/crash.go:18`), and the most its reader takes at once (Flint `internal/telemetry/collect.go:15`). |
| `flint::frame::FRAME_LIMIT` | 16 MiB | O | The longest message between Flint's own processes (Flint `internal/agent/agent.go:220`), which the rules of a config come through; a longer length is not a frame. |
| `flint::measure::BODY_LIMIT` | 16 KiB | O | What Flint's core reads of the page that names the exit address (Flint `internal/core/core.go:149`). |
| `flint::measure::SAMPLES` | 3 | O | The round trips Flint's core times, of which it gives the middle one (Flint `internal/core/core.go:95`): both cores have to measure one server alike. |

## Wire And Format Constants

| Item or module | Spec |
|---|---|
| `flint::info::API` | The number of the contract between Flint and its cores, `api` in Flint's `internal/cores/lines/release.json`; Flint raises it when an older core would not serve it |
