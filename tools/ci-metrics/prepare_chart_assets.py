import base64
import hashlib
import io
import tarfile
from pathlib import Path
from urllib.request import urlopen


VERSION = "4.5.1"
SHA512 = "GIjfiT9dbmHRiYi6Nl2yFCq7kkwdkp1W/lp2J99rX0yo9tgJGn3lKQATztIjb5tVtevcBtIdICNWqlq5+E8/Pw=="
STATIC = Path(__file__).resolve().parent / "app" / "static"


def main():
    url = f"https://registry.npmjs.org/chart.js/-/chart.js-{VERSION}.tgz"
    with urlopen(url, timeout=30) as response:
        package = response.read()
    checksum = base64.b64encode(hashlib.sha512(package).digest()).decode("ascii")
    if checksum != SHA512:
        raise SystemExit(f"Chart.js {VERSION} package checksum mismatch")

    with tarfile.open(fileobj=io.BytesIO(package), mode="r:gz") as archive:
        for member, name in (
            ("package/dist/chart.umd.min.js", "chart.umd.min.js"),
            ("package/LICENSE.md", "chart-license.md"),
        ):
            with archive.extractfile(member) as original:
                destination = STATIC / name
                staging = destination.with_suffix(destination.suffix + ".tmp")
                staging.write_bytes(original.read())
                staging.replace(destination)

    print(f"Prepared Chart.js {VERSION} and its license in {STATIC}")


if __name__ == "__main__":
    main()
