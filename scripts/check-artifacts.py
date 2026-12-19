#!/usr/bin/env python3
"""Validate staged release inputs and final Lazycat tar/zip packages."""
import argparse
import gzip
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import struct
import subprocess
import tarfile
import tempfile
import zipfile

import yaml

FONTS = ["NotoSansCJK-Regular.ttc", "DejaVuSans.ttf"] + [
    f"{n}-Regular.ttf" for n in ("NotoSans", "NotoSansArabic", "NotoSansHebrew", "NotoSansDevanagari", "NotoSansThai")
]
BANNED = {"discovery-api-auth.json", "api-auth-token"}


def req(ok, msg):
    if not ok:
        raise ValueError(msg)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def elf(data):
    req(data[:6] == b"\x7fELF\x02\x01" and struct.unpack_from("<H", data, 18)[0] == 62, "expected x86_64 ELF")


def elf_info(data):
    with tempfile.NamedTemporaryFile() as f:
        f.write(data)
        f.flush()
        return subprocess.check_output(["readelf", "-d", "-V", f.name], text=True, env={**os.environ, "LC_ALL": "C"})


def validate_payload(files):
    req(not any(PurePosixPath(p).name in BANNED for p in files), "debug credentials must not be packaged")
    data, mode = files["ferryman-web"]
    req(mode & 0o111, "ferryman-web is not executable")
    elf(data)
    info = elf_info(data)
    needed = set(re.findall(r"Shared library: \[(.*?)\]", info))
    versions = set(re.findall(r"GLIBC_[0-9.]+", info))
    req(needed <= {p.removeprefix("web-libs/") for p in files if p.startswith("web-libs/")}, f"unbundled lib: {needed}")
    for name in FONTS:
        req(bool(files[f"fonts/{name}"][0]), f"empty font: {name}")
    for pkg in ("fonts-noto-cjk", "fonts-noto-core", "fonts-dejavu-core"):
        req(bool(files[f"fonts/{pkg}.copyright"][0]), f"missing license: {pkg}")
    req(b"BEGIN CERTIFICATE" in files["ca-certificates.crt"][0], "missing CA bundle")
    req(b"dns" in files["nsswitch.conf"][0], "missing DNS config")
    req(b"/assets/" in files["assets/index.html"][0], "missing built frontend")
    req(any(p.startswith("assets/assets/") and p.endswith(".js") for p in files), "missing frontend JS")
    for p, (lib, _) in files.items():
        if p.startswith("web-libs/"):
            elf(lib)
    avail = set(re.findall(r"GLIBC_[0-9.]+", elf_info(files["web-libs/libc.so.6"][0])))
    req(versions <= avail, f"sysroot cannot provide {versions - avail}")
    return {"target": "x86_64-unknown-linux-gnu", "needed": sorted(needed), "glibc": sorted(versions)}


def verify_manifest(files):
    meta = json.loads(files["artifacts.json"][0])
    actual = {p: sha(d) for p, (d, _) in files.items() if p != "artifacts.json"}
    req(meta["sha256"] == actual, "artifact files differ from checksum manifest")
    req(meta["binary"] == validate_payload(files), "binary metadata mismatch")


def archive_files(data):
    out = {}
    buf = io.BytesIO(data)
    if zipfile.is_zipfile(buf):
        with zipfile.ZipFile(buf) as z:
            entries = [(i.filename, z.read(i), i.external_attr >> 16) for i in z.infolist() if not i.is_dir()]
    else:
        buf.seek(0)
        with tarfile.open(fileobj=buf, mode="r:*") as t:
            entries = [(i.name, t.extractfile(i).read(), i.mode) for i in t if i.isfile()]
    for name, content, mode in entries:
        p = PurePosixPath(name)
        req(not p.is_absolute() and ".." not in p.parts, f"invalid archive path {name}")
        req(p.name not in BANNED, "debug credentials must not be packaged")
        req(p.as_posix() not in out, f"duplicate archive path {name}")
        out[p.as_posix()] = (content, mode)
    return out


def check_lpk(path):
    files = archive_files(path.read_bytes())
    pkg = yaml.safe_load(files["package.yml"][0])
    perms = pkg.get("permissions", {}).get("required", [])
    req(pkg["package"] == "cloud.lazycat.app.ferryman", "wrong release package identity")
    req("lzcapp.user_delegate" in perms and "net.lan" in perms, "missing required permissions")
    req(not any(p.startswith("exports/aipod/") for p in files), "unexpected AI Pod resource")
    manifest = yaml.safe_load(files["manifest.yml"][0])
    req(set(manifest["services"]) == {"web"} and manifest["services"]["web"]["image"].startswith("embed:ferryman-web"), "invalid web service")
    images = yaml.safe_load(files["images.lock"][0])["images"]
    req(set(images) == {"ferryman-web"} and not images["ferryman-web"].get("upstream"), "invalid images.lock")
    lock = images["ferryman-web"]
    index = json.loads(files["images/index.json"][0])
    desc = next(i for i in index["manifests"] if i.get("annotations", {}).get("org.opencontainers.image.ref.name") == "ferryman-web")

    def oci_json(ref):
        d = ref["digest"].removeprefix("sha256:")
        b = files[f"images/blobs/sha256/{d}"][0]
        req(sha(b) == d, "corrupted OCI metadata")
        return json.loads(b)

    img = oci_json(desc)
    cfg = oci_json(img["config"])
    req(cfg["architecture"] == "amd64" and cfg["os"] == "linux", "wrong image platform")
    req(cfg["config"]["Entrypoint"] == ["/usr/local/bin/ferryman-web"], "wrong entrypoint")
    req([l["digest"] for l in img["layers"]] == [l["digest"] for l in lock["layers"]], "OCI/lock layer mismatch")
    req(len(cfg["rootfs"]["diff_ids"]) == len(lock["layers"]), "wrong OCI layer count")
    rootfs = {}
    for idx, layer in enumerate(lock["layers"]):
        req(layer["source"] == "embed", "missing embedded layer")
        d = layer["digest"].removeprefix("sha256:")
        blob = files[f"images/blobs/sha256/{d}"][0]
        req(sha(blob) == d, "corrupted OCI layer")
        raw = gzip.decompress(blob) if blob.startswith(b"\x1f\x8b") else blob
        req("sha256:" + sha(raw) == cfg["rootfs"]["diff_ids"][idx], "OCI layer diff_id mismatch")
        contents = archive_files(raw)
        req(not any(PurePosixPath(p).name.startswith(".wh.") for p in contents), "unexpected whiteout")
        rootfs.update(contents)
    meta = json.loads(rootfs["app/artifacts.json"][0])
    payload = {"artifacts.json": rootfs["app/artifacts.json"]}
    mapping = {"ferryman-web": "usr/local/bin/ferryman-web", "nsswitch.conf": "etc/nsswitch.conf", "ca-certificates.crt": "etc/ssl/certs/ca-certificates.crt"}
    for name in meta["sha256"]:
        if name in mapping:
            img_path = mapping[name]
        elif name.startswith("web-libs/"):
            img_path = "lib/x86_64-linux-gnu/" + name.removeprefix("web-libs/")
        elif name.startswith("fonts/"):
            img_path = "app/" + name
        elif name.startswith("assets/"):
            img_path = "app/web/" + name.removeprefix("assets/")
        else:
            raise ValueError(f"unexpected artifact {name}")
        payload[name] = rootfs[img_path]
    req(rootfs["lib64/ld-linux-x86-64.so.2"][0] == payload["web-libs/ld-linux-x86-64.so.2"][0], "wrong ELF loader")
    verify_manifest(payload)
    print(f"Validated {path}: {len(payload)} payload files, {path.stat().st_size} bytes")


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("action", choices=["write", "check", "lpk"])
    p.add_argument("kind", choices=["web"])
    p.add_argument("path", type=Path)
    args = p.parse_args()
    if args.action == "lpk":
        return check_lpk(args.path)
    files = {f.relative_to(args.path).as_posix(): (f.read_bytes(), f.stat().st_mode) for f in args.path.rglob("*") if f.is_file()}
    if args.action == "write":
        meta = {
            "binary": validate_payload(files),
            "rustc": subprocess.check_output(["rustc", "--version"], text=True).strip(),
            "cargo_lock_sha256": sha(Path("Cargo.lock").read_bytes()),
            "sha256": {k: sha(d) for k, (d, _) in sorted(files.items()) if k != "artifacts.json"},
        }
        (args.path / "artifacts.json").write_text(json.dumps(meta, indent=2) + "\n")
        ts = int(os.environ.get("SOURCE_DATE_EPOCH") or subprocess.check_output(["git", "log", "-1", "--format=%ct"], text=True).strip())
        for e in [args.path, *args.path.rglob("*")]:
            os.utime(e, (ts, ts))
    else:
        verify_manifest(files)
    print(f"Validated web artifacts: {args.path}")


if __name__ == "__main__":
    main()
