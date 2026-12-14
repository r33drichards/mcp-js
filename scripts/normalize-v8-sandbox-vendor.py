"""Repack Gitiles archives with a stable checksum for Nix and non-Nix builds."""

import sys
import tarfile

# Gitiles stamps every entry with the time of the HTTP request, even for an
# immutable commit. Repack without extracting anything until the hash matches.
with (
    tarfile.open(sys.argv[1], "r|gz") as src,
    tarfile.open(sys.argv[2], "w|", format=tarfile.GNU_FORMAT) as dst,
):
    for entry in src:
        entry.mtime = 0
        entry.pax_headers.clear()
        dst.addfile(entry, src.extractfile(entry) if entry.isfile() else None)
