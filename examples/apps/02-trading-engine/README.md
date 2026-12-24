# 02 — Limit-order matching engine

A self-contained price-time-priority matching engine. No external
services — everything in-process so the focus stays on Typhon's
type system, sealed unions, and pattern matching.

- **Limit-order book** (bids + asks, sorted by price-time priority)
- **Matching engine** that produces fills and updates the book
- **Risk gate** checking submitted orders against current positions and per-symbol limits
- **Trader accounts** with simple cash + position accounting
- **Market-data fan-out** modelled as a sealed-union event stream
- **Backtest runner** that replays a synthetic order tape

## Files

| File | Responsibility |
|---|---|
| `src/domain/ids.ty` | `newtype` wrappers — `Symbol`, `OrderId`, `TraderId` |
| `src/domain/money.ty` | `newtype Price = int`, `newtype Qty = int`, `newtype Notional = int` (all stored as integer ticks/cents) + arithmetic helpers |
| `src/domain/orders.ty` | Sealed-union order types, status, and side enums |
| `src/runtime/book.ty` | Order-book data structure with `impl`-attached methods |
| `src/runtime/risk.ty` | Pre-trade risk gates (`Result`-returning) |
| `src/runtime/engine.ty` | Matching engine producing fills + sealed-union market events |
| `src/domain/portfolio.ty` | Trader accounts, cash + position bookkeeping |
| `src/runtime/feed.ty` | Synthetic order-tape generator for backtests |
| `src/main.ty` | CLI entry that runs a backtest and prints a summary |

## Features exercised

- `newtype` for prices, quantities, notional values and IDs
- Frozen value types for `Order` and `Fill`
- `pub` markers throughout for an explicit public surface
- `freeze let` for tick and lot sizes
- Sealed-union order types + exhaustive `match`
- `Result[T, RiskError]` from the risk gate
- `interface` for the market-event sink so the engine doesn't depend on the printer

## Running

```bash
cd examples/apps/02-trading-engine
tyc check src/
tyc build
python build/main.py
```

The backtest writes a one-line summary per fill plus an aggregate P&L
table at the end. Both parties to each trade settle at the resting order’s
price. Across all three accounts, quantities should sum to zero and cash
should total 3,000,000 cents. The risk gate checks positions at submission
and does not reserve capacity for outstanding orders.
