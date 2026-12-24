# 04 — Event-sourced banking

This example records commands as events in an in-memory log. Replaying
those events reconstructs account balances, ledger entries and an audit
trail. Each transfer between distinct accounts produces one event carrying
both debit and credit amounts. The FX table and AML rules use simplified
demo values.

- **Commands** — what the user *intends* (OpenAccount, Deposit, Transfer, …)
- **Events** — what *actually happened* (AccountOpened, MoneyDeposited, …)
- **Aggregates** — `Account` is reconstituted from its event slice
- **Projections** — `LedgerProjection`, `BalanceProjection`, `AuditProjection`
- **AML pipeline** — composable rules returning `Result[None, AmlRejection]`
- **FX** — `freeze let` rate card with `newtype Currency`

## Files

| File | Responsibility |
|---|---|
| `src/domain/ids.ty` | `newtype` IDs: `AccountId`, `CustomerId`, `TransactionId`, `Currency` |
| `src/domain/money.ty` | `newtype Money = int` (minor units) + FX rate card |
| `src/domain/events.ty` | Sealed-union event log + envelope |
| `src/domain/commands.ty` | Sealed-union of accepted commands |
| `src/aggregate/aggregate.ty` | `Account` rebuilt by folding events |
| `src/application/projections.ty` | Balance + ledger + audit projections |
| `src/aggregate/aml.ty` | Composable AML rules over `Result` |
| `src/application/handlers.ty` | Command handlers: command → event(s) (or rejection) |
| `src/storage/store.ty` | In-memory append-only event store and snapshot metadata helpers |
| `src/main.ty` | Worked sample: open accounts → fund → transfer → query |

## Features exercised

- Sealed unions for commands, events and rejection reasons
- `newtype` for all monetary types and IDs
- `freeze let` for the FX rate card (deep-immutable: nested currencies can't be swapped at runtime)
- `comptime let` for the base currency
- `Result[list[EventEnvelope], RejectionReason]` from each command handler
- `pub` markers on the public command/event surface
- `frozen class` events — every event is immutable

## Running

```bash
cd examples/apps/04-event-sourced-banking
tyc check src/
tyc build
python build/main.py
```

The demo records nine events and rejects four commands. Check that
the replayed balances match the projections, with Alice at 90,000 USD,
Bob at 59,200 EUR and Carol at 5,000 USD.
