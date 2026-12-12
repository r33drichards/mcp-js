# Limit immutable heap snapshot storage

Limit snapshots to 4,096 objects and 8 GiB per store. Serialize local publication with a file lock and reserve S3 space with a conditional manifest. Repeated publication of the same digest does not consume additional quota.

Upgrade all writers before resuming writes. The S3 snapshot backend needs
permission to list the owner prefix during initial accounting and to read
and conditionally write the owner-scoped `.heap-quota-v1` manifest.
Keep that manifest with its snapshots during backups and restores.
