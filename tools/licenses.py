"""exeに組み込まれるクレートのライセンスを THIRD_PARTY_LICENSES.txt にまとめる。

使い方: プロジェクト直下で python -I tools/licenses.py
依存を更新したら作り直す。
"""
import html
import json
import pathlib
import re
import subprocess

TARGET = "x86_64-pc-windows-msvc"
NAMES = ("license", "licence", "copying", "copyright", "unlicense", "notice")
# Rustの標準ライブラリに含まれ、Windowsで組み込まれうる他作のクレート。
# 同じ名前で版の違うものがあれば、どれが組み込まれるかは分からないので、全部載せる
STD_PARTS = ("cfg-if", "hashbrown", "libm", "rustc-demangle", "windows-link", "windows-sys")


def cargo(*args):
    r = subprocess.run(["cargo", *args, "--locked"], capture_output=True, text=True, encoding="utf-8", check=True)
    return r.stdout


def standard(crates, key):
    """ライセンス文を同梱していないクレート用に、他のクレートから定型文を借りる。"""
    for c in crates:
        for f in c["files"]:
            text = f.read_text(encoding="utf-8", errors="replace")
            if key in text[:400] and len(text) < 13_000:
                return text
    raise SystemExit(f"定型文が見つからない: {key}")


def choose(c):
    """複数から選べるものはMITを優先し、「かつ」のものは全部載せる。"""
    files = c["files"]
    if " AND " in c["license"]:
        return files
    notice = [f for f in files if f.name.lower().startswith("notice")]
    for key in ("mit", "apache"):
        found = [f for f in files if key in f.name.lower()]
        if found:
            return found + [n for n in notice if n not in found]
    return files


def std_owners(page):
    """Rust本体のソースに取り込まれた、別の作者のコードの (場所, ライセンス, 作者)。"""
    out = []
    part = page.split('id="in-tree-files"')[1].split('id="out-of-tree-dependencies"')[0]
    for box in part.split("<b>File/Directory:</b>")[1:]:
        license = html.unescape(re.search(r"<b>License:</b>(.*?)</p>", box, re.S)[1]).strip()
        # プログラムに組み込んだときは表示しなくてよい、という例外がついている。場所が書かれていないこともある
        if "LLVM-exception" in license:
            continue
        where = re.search(r"<code>(.*?)</code>", box)[1]
        for who in re.findall(r"<b>Copyright:</b>(.*?)</p>", box, re.S):
            who = html.unescape(who).strip()
            # Windowsでは使われないものと、Rust自身の表示(別に載せる)は除く
            if "fuchsia" not in where and "Rust Project" not in who:
                out.append((where, license, who))
    if len(out) < 3:
        raise SystemExit("標準ライブラリの表示の形式が変わった")
    return out


def std_parts(page):
    """Rust付属の著作権表示から、必要なクレートの (名前, ライセンス, 文面) を取り出す。"""
    out = []
    for section in re.split(r"<h3>", page)[1:]:
        title = html.unescape(section.split("</h3>")[0]).split()[-1]
        if title.rsplit("-", 1)[0] not in STD_PARTS:
            continue
        license = html.unescape(re.search(r"<b>License:</b>(.*?)</p>", section, re.S)[1]).strip()
        notices = dict(re.findall(r"<code>([^<]*)</code></summary>\s*<pre>(.*?)</pre>", section, re.S))
        # 「LICENSE.txt」のように、名前から種類が分からないこともある
        keys = sorted(notices)
        key = next((k for k in keys if "MIT" in k.upper()), None) or next(k for k in keys if k.upper().startswith("LICENSE"))
        text = html.unescape(notices[key]).strip()
        out.append((title, license, "\n".join(l.rstrip() for l in text.splitlines())))
    missing = set(STD_PARTS) - {t.rsplit("-", 1)[0] for t, _, _ in out}
    if missing:
        raise SystemExit(f"標準ライブラリの表示が見つからない: {missing}")
    return out


def main():
    tree = cargo("tree", "--target", TARGET, "-e", "normal", "--prefix", "none", "-f", "{p}")
    used = {tuple(l.split()[:2]) for l in tree.splitlines() if l and "(proc-macro)" not in l}
    crates = []
    for p in json.loads(cargo("metadata", "--format-version", "1", "--filter-platform", TARGET))["packages"]:
        if p["source"] is None or (p["name"], "v" + p["version"]) not in used:
            continue
        home = pathlib.Path(p["manifest_path"]).parent
        found = lambda files: sorted(f for f in files if f.is_file() and f.name.lower().startswith(NAMES) and f.suffix != ".rs")
        crates.append({
            "name": f"{p['name']} {p['version']}",
            "license": p["license"],
            "url": p["repository"] or "",
            "files": found(home.iterdir()),
            # クレートの中に取り込まれた、別の作者のコード
            "inner": found((home / "src").rglob("*")),
        })
    crates.sort(key=lambda c: c["name"])

    groups = {}
    for c in crates:
        if c["files"]:
            texts = [f.read_text(encoding="utf-8", errors="replace") for f in choose(c)]
        elif "Apache-2.0" in c["license"]:
            texts = [standard(crates, "Apache License")]
        elif "BSL-1.0" in c["license"]:
            texts = [standard(crates, "Boost Software License")]
        else:
            raise SystemExit(f"ライセンス文がない: {c['name']} ({c['license']})")
        texts += [f.read_text(encoding="utf-8", errors="replace") for f in c["inner"]]
        for t in texts:
            t = "\n".join(l.rstrip() for l in t.strip().splitlines())
            groups.setdefault(" ".join(t.split()), (t, []))[1].append(c)

    # Rustの標準ライブラリも組み込まれる
    root = pathlib.Path(subprocess.run(["rustc", "--print", "sysroot"], capture_output=True, text=True, check=True).stdout.strip())
    doc = root / "share/doc/rust"
    mit = (doc / "licenses/MIT.txt").read_text(encoding="utf-8").strip()
    page = (doc / "COPYRIGHT-library.html").read_text(encoding="utf-8")
    owners = std_owners(page)
    mit = mit.replace("Copyright (c) <year> <copyright holders>", "\n".join(
        ["Copyright (c) The Rust Project Contributors"]
        + [f"Copyright (c) {who} ({where})" for where, license, who in owners if "MIT" in license]
    ))
    unicode = [f"{where}: Copyright (c) {who}" for where, license, who in owners if license == "Unicode-3.0"]
    unicode_text = (doc / "licenses/Unicode-3.0.txt").read_text(encoding="utf-8").strip()
    parts = std_parts(page)

    line = "=" * 78
    out = ["ssd-check に組み込まれているソフトウェアのライセンス", "", "一覧:", ""]
    out += [f"  {c['name']}  ({c['license']})  {c['url']}".rstrip() for c in crates]
    out += ["  Rust standard library  (MIT OR Apache-2.0)  https://github.com/rust-lang/rust"]
    out += [f"    その一部: {name}  ({license})" for name, license, _ in parts] + [""]
    for text, users in sorted(groups.values(), key=lambda g: (-len(g[1]), g[1][0]["name"])):
        out += [line, "対象: " + ", ".join(u["name"] for u in users), line, "", text, ""]
    out += [line, "対象: Rust standard library", line, "", mit, ""]
    out += [line, "対象: Rust standard library に含まれる " + ", ".join(unicode), line, "", unicode_text, ""]
    for name, _, text in parts:
        out += [line, f"対象: Rust standard library に含まれる {name}", line, "", text, ""]
    pathlib.Path("THIRD_PARTY_LICENSES.txt").write_text("\n".join(out), encoding="utf-8", newline="\n")
    print(f"{len(crates)}個のクレート、{len(groups)}種類の文面")


main()
