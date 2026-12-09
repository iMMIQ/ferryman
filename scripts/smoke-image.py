#!/usr/bin/env python3
"""Start a packaged Web image and probe its API and frontend assets."""
import argparse
import json
import re
import subprocess
import time
import urllib.request

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("kind", choices=["web"])
parser.add_argument("image")
args = parser.parse_args()
container = subprocess.check_output([
    "docker", "run", "--rm", "-d", "--runtime=runc", "-p", "127.0.0.1::8080",
    "-e", "FERRYMAN_ALLOW_LOCAL_USER=true", "-e", "FERRYMAN_DATA_DIR=/tmp/ferryman",
    "-e", "FERRYMAN_MODEL_DISCOVERY_URL=", "-e", "LD_PRELOAD=",
    args.image,
], text=True).strip()
try:
    origin = "http://" + subprocess.check_output(["docker", "port", container, "8080"], text=True).strip()
    for attempt in range(60):
        try:
            with urllib.request.urlopen(origin + "/api/config", timeout=2) as res:
                json.load(res)
            with urllib.request.urlopen(origin + "/", timeout=2) as res:
                html = res.read().decode()
            assets = re.findall(r'(?:src|href)="(/assets/[^\"]+)"', html)
            assert assets, "frontend assets not referenced"
            for asset in assets:
                with urllib.request.urlopen(origin + asset, timeout=2) as res:
                    assert res.read(), f"empty frontend asset: {asset}"
                    assert "text/html" not in res.headers.get("Content-Type", ""), asset
            print(f"Packaged web smoke passed: {args.image}")
            break
        except (OSError, ValueError):
            if attempt == 59:
                raise
            time.sleep(1)
finally:
    subprocess.run(["docker", "logs", container], check=False)
    subprocess.run(["docker", "stop", container], check=False, stdout=subprocess.DEVNULL)
