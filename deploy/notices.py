#!/usr/bin/env python3
# Copyright 2026 Crosstalk (https://getcrosstalk.app)
# Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.
"""Writes THIRD-PARTY-NOTICES: the licence of every library built into Crosstalk, on every system.

Run it after changing a dependency, on a Mac with Rust and mingw-w64. With --check, it only makes sure
the file lists the libraries in use now.
"""
import html, os, re, subprocess, sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "THIRD-PARTY-NOTICES"
LICENCE_FILE = re.compile(r"(licen[cs]e|copying|copyright|notice|unlicense)", re.I)
TARGETS = {  # the downloads, then a server with everything in it
    "aarch64-apple-darwin": ["--no-default-features"],
    "x86_64-apple-darwin": ["--no-default-features"],
    "x86_64-pc-windows-gnu": ["--no-default-features"],
    "aarch64-unknown-linux-gnu": [],
    "x86_64-unknown-linux-gnu": [],
}


def run(*command):
    return subprocess.run(command, cwd=ROOT, check=True, capture_output=True, text=True).stdout


def libraries():
    """(name, version, licence, folder) for each library that ends up in the program."""
    found = {}
    for target, options in TARGETS.items():
        tree = run("cargo", "tree", "--locked", "-e", "normal", "--target", target, *options, "--prefix", "none", "-f", "{p}|{l}")
        for line in tree.splitlines():
            package, licence = line.removesuffix(" (*)").split("|")
            name, version = package.split()[:2]
            if name != "crosstalk":
                found[name, version[1:]] = licence
    cargo = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
    for (name, version), licence in sorted(found.items()):
        folder = next(cargo.glob(f"registry/src/*/{name}-{version}"), None)
        yield name, version, licence, folder


def tidy(text):
    return "\n".join(line.rstrip() for line in text.replace("\r\n", "\n").replace("\f", "").strip("\n").split("\n"))


def main():
    used = list(libraries())
    if "--check" in sys.argv:
        listed = set(re.findall(r"^- (\S+) (\S+) \(", OUT.read_text().split("\n## Rust", 1)[0], re.M))
        now = {(name, version) for name, version, *_ in used}
        if listed != now:
            names = ", ".join(sorted(f"{n} {v}" for n, v in listed ^ now))
            sys.exit(f"THIRD-PARTY-NOTICES is out of date ({names}). Run: python3 deploy/notices.py")
        return

    texts = {}  # the same words, however they are wrapped, appear once

    def add(owner, text):
        key = " ".join(text.split())
        texts.setdefault(key, (tidy(text), []))[1].append(owner)

    for name, version, _, folder in used:
        files = [f for f in sorted(folder.rglob("*")) if f.is_file() and LICENCE_FILE.match(f.name) and f.suffix not in (".rs", ".py", ".go")] if folder else []
        if not files:
            sys.exit(f"no licence file found for {name} {version}")
        for f in files:
            add(f"{name} {version}", f.read_text(errors="replace"))

    # Rust's own standard library is part of every Rust program, and comes with a list like this one.
    page = (Path(run("rustc", "--print", "sysroot").strip()) / "share/doc/rust/COPYRIGHT-library.html").read_text()
    plain = lambda s: html.unescape(re.sub(r"<[^>]+>", "", s))
    rust, blocks = [], re.split(r"<h3>", page)[1:]
    for block in blocks:
        crate = plain(block.split("</h3>")[0]).replace("📦", "").strip()
        licence = re.search(r"License:(?:</b>)?\s*([^<]+)", block)
        rust.append(f"- {crate} ({html.unescape(licence[1]).strip()})")
        for notice in re.findall(r"<pre[^>]*>(.*?)</pre>", block, re.S):
            add(f"{crate}, in Rust's standard library", plain(notice))
    if len(rust) < 5 or not any("in Rust's" in o for _, owners in texts.values() for o in owners):
        sys.exit("could not read the Rust standard library's notices")

    mingw = next(iter(sorted(Path(run("brew", "--prefix", "mingw-w64").strip()).glob("COPYING*"))), None)
    if not mingw:
        sys.exit("no licence file found for mingw-w64")
    add("mingw-w64 runtime, in the Windows download", mingw.read_text(errors="replace"))

    out = ["# Third-party notices", "",
           "Crosstalk is built with the software below. Each part keeps its own licence, and Crosstalk's licence", "doesn't change it. Where a part offers a choice of licences, any one of them can be used.", "",
           "This file is made by deploy/notices.py.", "", "## Libraries", ""]
    out += [f"- {name} {version} ({licence})" for name, version, licence, _ in used]
    out += ["", "## Rust's standard library", "", "Copyright The Rust Project Developers (https://thanks.rust-lang.org). Apache-2.0 OR MIT. It includes:", "", *rust,
            "", "## Windows download", "", "- mingw-w64 runtime", "", "## Licence texts", ""]
    for text, owners in texts.values():
        out += ["=" * 80, "Applies to: " + ", ".join(dict.fromkeys(owners)), "=" * 80, "", text, ""]
    OUT.write_text("\n".join(out))
    print(f"{len(used)} libraries, {len(texts)} different licence texts, {OUT.stat().st_size // 1024} KB")


main()
