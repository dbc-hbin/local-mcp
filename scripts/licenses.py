"""Collect notices from the locked Cargo graph for the release platform."""

import json
from pathlib import Path
import re
import sys


# These crates publish the license only at the repository root. Recheck it
# when the locked source revision changes.
UPSTREAM = {
    "https://github.com/dropbox/rust-alloc-no-stdlib": {"ae42d22078b98549e987d2f03d12df7b984fde47"},
    "https://github.com/Michael-F-Bryan/include_dir": {"d742c6fffce99ee89da91b934e7ce6fb2a82680c"},
    "https://github.com/madsmtm/objc2": {
        "b4167b582b2f75f9a1be75495c41b765344fd03c",
        "8852b424193ca41602281b3d7540d7c8ed51e49a",
        "d7d2fa23ceaa5e6096c923b081040e5d81b3b9df",
        "7b1abfd750a2cacaea71d6a56ecfb83cb7de560b",
        "8d214f5477365ffcbcbb7de058c86ed9a518efb7",
    },
}

# uuid-simd and vsimd refer to ../../LICENSE outside the published crates.
SIMD_REVISION = "d74c030d9dc4f3cae02146d1f497ff62726ef09a"
SIMD_LICENSE = b"""MIT License

Copyright (c) 2021 Nugine

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
"""


def source(package):
    return Path(package["manifest_path"]).parent


def notices(package, packages):
    root = source(package)
    paths = {
        path for path in root.rglob("*")
        if re.match(r"^(licen[cs]e|unlicense|copying|copyright|notice|patents)(?:$|[-_.])",
                    path.name, re.IGNORECASE) and path.is_file()
    }
    if package["license_file"]:
        paths.add(root / package["license_file"])

    # The bindings share the repository license; QuickJS has its own notice.
    name = package["name"]
    if name in ("rquickjs-core", "rquickjs-sys"):
        wrapper = packages["rquickjs", package["version"]]
        yield "rquickjs/LICENSE", (source(wrapper) / "LICENSE").read_bytes()
        if name == "rquickjs-sys":
            paths.add(root / "quickjs/LICENSE")
    elif not paths and name in ("uuid-simd", "vsimd") and package["license"] == "MIT":
        revision = json.loads((root / ".cargo_vcs_info.json").read_text())["git"]["sha1"]
        if revision != SIMD_REVISION:
            raise SystemExit(f"Review the upstream {name} notice at {revision}")
        yield f"https://github.com/Nugine/simd/blob/{revision}/LICENSE", SIMD_LICENSE
    elif not any(p.parent == root for p in paths) and package["repository"] in UPSTREAM:
        repo = package["repository"]
        revision = json.loads((root / ".cargo_vcs_info.json").read_text())["git"]["sha1"]
        if revision not in UPSTREAM[repo]:
            raise SystemExit(f"Review the upstream {name} notice at {revision}")
        notice = Path(__file__).parent / "licenses" / repo.rsplit("/", 1)[1]
        filename = "LICENSE.md" if notice.name == "objc2" else "LICENSE"
        yield f"{repo}/blob/{revision}/{filename}", notice.read_bytes()
    elif not any(p.parent == root for p in paths) and not package["license_file"]:
        raise SystemExit(f"No package license text for {name} {package['version']}")

    for path in sorted(paths):
        relative = path.resolve().relative_to(root.resolve())
        yield relative.as_posix(), path.read_bytes()


def main():
    metadata = json.load(sys.stdin)
    packages = {(p["name"], p["version"]): p for p in metadata["packages"]
                if p["id"] not in metadata["workspace_members"]}
    if not packages:
        raise SystemExit("Missing dependency graph")
    out = sys.stdout.buffer
    out.write(b"Third-party notices for lmcp (including build and bundled sources)\n")
    for (name, version), package in sorted(packages.items()):
        license_id = package["license"] or package["license_file"]
        out.write(f"\n{'=' * 72}\n{name} {version} — {license_id}\n".encode())
        for label, text in notices(package, packages):
            if not text.strip() or b"\0" in text:
                raise SystemExit(f"Invalid license text for {name}: {label}")
            out.write(f"\n--- {label} ---\n\n".encode() + text + b"\n")


if __name__ == "__main__":
    main()
