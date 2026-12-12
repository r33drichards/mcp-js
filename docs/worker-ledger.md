# Limit scheduled worker replay ledger storage

Account for existing records at startup and publish reservation pairs atomically under a 256 MiB logical budget. Retain prior receipts when the budget is full to preserve replay protection.

Never clear a ledger while old dispatches can still be accepted. The logical limit excludes physical database overhead.
