# Bound persistent heap tags and filesystem label history

Reserve rows through persistent compare-and-swap counters for tag and label writes. Limit row sizes and count tombstones and reflog entries. Interrupted reservations may consume capacity.

Each index allows 4,096 reservations. A tag row including its key can use up to 16 KiB. A label name can use up to 1 KiB.
