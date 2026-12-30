"""exe に入る部品のライセンス一覧 THIRD-PARTY-LICENSES.txt を作る。

使い方: python -X utf8 tools/gen_licenses.py
依存を変えたら作り直す（CI が差を調べる）。
"""

import json
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PREFIXES = ("LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE", "UNLICENSE")
# クレートに許諾文が入っていないもの
MISSING = {
    "webview2-com": "webview2-rs.txt",
    "webview2-com-macros": "webview2-rs.txt",
    "webview2-com-sys": "webview2-rs.txt",
}
OTHERS = [
    ("Microsoft WebView2 Loader (statically linked)", "licenses/WebView2Loader.txt"),
    ("DotGothic16 (subset, SIL OFL 1.1)", "src/player/DotGothic16-OFL.txt"),
    ("Ark Pixel Font (modified subset, SIL OFL 1.1)", "src/player/ArkPixel-OFL.txt"),
]


def read(path: Path) -> str:
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    return "\n".join(line.rstrip() for line in lines).strip()


def texts(package: dict) -> list[str]:
    name = package["name"]
    if name in MISSING:
        return [read(ROOT / "licenses" / MISSING[name])]
    folder = Path(package["manifest_path"]).parent
    found = [read(p) for p in sorted(folder.iterdir()) if p.is_file() and p.name.upper().startswith(PREFIXES)]
    if not found:
        raise SystemExit(f"{name}: 許諾文が見つかりません。licenses/ に置いて MISSING に足してください")
    return found


def main() -> None:
    command = ["cargo", "metadata", "--format-version", "1", "--locked"]
    command += ["--filter-platform", "x86_64-pc-windows-msvc"]
    done = subprocess.run(command, cwd=ROOT, check=True, capture_output=True)
    packages = [p for p in json.loads(done.stdout)["packages"] if p["source"]]
    groups: dict[str, list[str]] = {}
    for package in sorted(packages, key=lambda p: (p["name"], p["version"])):
        label = f"{package['name']} {package['version']} ({package['license']})"
        for text in texts(package):
            groups.setdefault(text, []).append(label)
    for label, path in OTHERS:
        groups.setdefault(read(ROOT / path), []).append(label)
    rule = "=" * 80
    out = ["Third-party licenses", "",
           "The Rust standard library is also linked: see RUST-LIBRARY-LICENSES.html in the release zip",
           "or https://www.rust-lang.org/policies/licenses"]
    for text, labels in groups.items():
        out += ["", rule, *labels, rule, "", text]
    (ROOT / "THIRD-PARTY-LICENSES.txt").write_text("\n".join(out) + "\n", encoding="utf-8", newline="\n")
    print(f"{len(packages)} クレート、{len(groups)} 種類の許諾文")


if __name__ == "__main__":
    main()
