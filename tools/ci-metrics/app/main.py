import json
import os
from pathlib import Path

import uvicorn
from datasette.app import Datasette


ROOT = Path(__file__).resolve().parent


def serve():
    datasette = Datasette(
        immutables=[str(ROOT / "ci.db")],
        metadata=json.loads((ROOT / "metadata.json").read_text()),
        plugins_dir=str(ROOT / "plugins"),
        template_dir=str(ROOT / "templates"),
        static_mounts=[("dashboard-assets", str(ROOT / "static"))],
        settings={
            "max_returned_rows": 10000,
            "force_https_urls": os.environ.get("DATASETTE_FORCE_HTTPS") == "1",
        },
    )
    uvicorn.run(
        datasette.app(),
        host=os.environ.get("DATASETTE_HOST", "0.0.0.0"),
        port=int(os.environ.get("PORT", "8080")),
        loop="asyncio",
        http="h11",
        ws="none",
    )


if __name__ == "__main__":
    serve()
