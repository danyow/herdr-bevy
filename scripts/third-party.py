#!/usr/bin/env python3
"""第三方声明里的 Cargo 依赖清单，以及随发布产物分发的许可证全文。

用法：
  scripts/third-party.py                    重新生成 THIRD-PARTY-NOTICES.md 里的依赖清单
  scripts/third-party.py --check            只核对清单有没有过期，过期时退出码为 1
  scripts/third-party.py --licenses <文件>   把本项目、移植代码、Rust 标准库和全部依赖的许可证全文写进一个文件

改动 Cargo.lock 之后运行第一条。发布时运行第三条，把生成的文件与可执行文件放在一起分发。
依赖的信息来自 cargo metadata，缺少的依赖由 cargo 下载并按 Cargo.lock 校验。
"""
import html.parser
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
NOTICES = ROOT / "THIRD-PARTY-NOTICES.md"
BEGIN = "<!-- 依赖清单开始：由 scripts/third-party.py 生成，不要手工改 -->"
END = "<!-- 依赖清单结束 -->"
# 发布的平台，与 deny.toml 的 targets 一致。
TARGETS = ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl", "aarch64-apple-darwin", "x86_64-apple-darwin"]
LICENSE_FILE = re.compile(r"(?i)^(licen[sc]e|copying|copyright|notice|unlicense)")


def output(*argv):
    run = subprocess.run(argv, cwd=ROOT, stdout=subprocess.PIPE, text=True)
    if run.returncode:
        sys.exit(f"{' '.join(argv)} 失败")
    return run.stdout


def metadata(*extra):
    return json.loads(output("cargo", "metadata", "--format-version", "1", "--locked", *extra))


def order(package):
    return package["name"], [int(n) for n in re.findall(r"\d+", package["version"])], package["version"]


def table():
    packages = sorted((p for p in metadata()["packages"] if p["source"]), key=order)
    missing = [p["name"] for p in packages if not p["license"]]
    if missing:
        sys.exit("这些依赖没有声明许可证，先人工核对：" + "、".join(missing))
    rows = [f"| {p['name']} | {p['version']} | {p['license']} |" for p in packages]
    return "\n".join([BEGIN, "", f"共 {len(rows)} 个。", "", "| 名称 | 版本 | 许可证 |", "| --- | --- | --- |", *rows, "", END])


def split_notices():
    text = NOTICES.read_text(encoding="utf-8")
    if text.count(BEGIN) != 1 or text.count(END) != 1:
        sys.exit(f"{NOTICES.name} 里找不到依赖清单的起止标记")
    head, rest = text.split(BEGIN)
    return text, head, rest.split(END)[1]


def shipped():
    """编译进 hb 的依赖：从 hb 出发，四个平台合并，不含测试依赖。"""
    found = {}
    for target in TARGETS:
        data = metadata("--filter-platform", target)
        packages = {p["id"]: p for p in data["packages"]}
        nodes = {n["id"]: n for n in data["resolve"]["nodes"]}
        queue, seen = [p["id"] for p in data["packages"] if p["name"] == "hf" and not p["source"]], set()
        while queue:
            node = queue.pop()
            if node in seen:
                continue
            seen.add(node)
            queue += [d["pkg"] for d in nodes[node]["deps"] if any(k["kind"] != "dev" for k in d["dep_kinds"])]
        found.update({i: packages[i] for i in seen if packages[i]["source"]})
    return sorted(found.values(), key=order)


class Text(html.parser.HTMLParser):
    """取出 HTML 里的文字。"""
    def __init__(self):
        super().__init__()
        self.parts, self.skip = [], 0

    def handle_starttag(self, tag, attrs):
        self.skip += tag in ("style", "script")

    def handle_endtag(self, tag):
        self.skip -= tag in ("style", "script")

    def handle_data(self, data):
        if not self.skip:
            self.parts.append(data)


def standard_library():
    path = Path(output("rustc", "--print", "sysroot").strip()) / "share/doc/rust/COPYRIGHT-library.html"
    if not path.is_file():
        sys.exit(f"找不到 Rust 标准库的版权声明：{path}")
    reader = Text()
    reader.feed(path.read_text(encoding="utf-8"))
    return re.sub(r"\n\s*\n+", "\n\n", "".join(reader.parts)).strip()


def licenses(target):
    texts, missing = {}, []
    for package in shipped():
        folder = Path(package["manifest_path"]).parent
        # 内置的 C 库（例如 mimalloc）的许可证在子目录里。
        names = {p.resolve() for p in folder.rglob("*") if p.is_file() and LICENSE_FILE.match(p.name)}
        if package["license_file"]:
            names.add((folder / package["license_file"]).resolve())
        title = f"{package['name']} {package['version']}（{package['license']}）"
        if not names:
            missing.append(title)
        for path in sorted(names):
            texts.setdefault(path.read_text(encoding="utf-8", errors="replace").strip(), []).append(f"{title}：{path.relative_to(folder.resolve())}")
    if missing:
        sys.exit("这些依赖的源码包里没有许可证文件，先人工补上：" + "、".join(missing))
    line = "=" * 78
    parts = [("本项目", (ROOT / "LICENSE").read_text(encoding="utf-8")),
             ("herdr-bridge", (ROOT / "LICENSE.herdr-bridge").read_text(encoding="utf-8")),
             ("第三方声明", NOTICES.read_text(encoding="utf-8")),
             ("Rust 标准库", standard_library())]
    parts += [("\n".join(users), text) for text, users in texts.items()]
    Path(target).write_text("\n\n".join(f"{line}\n{title}\n{line}\n\n{text.strip()}" for title, text in parts) + "\n", encoding="utf-8")
    print(f"已写入 {target}：{len(texts)} 份依赖的许可证文本")


def main(args):
    if args[:1] == ["--licenses"] and len(args) == 2:
        return licenses(args[1])
    if args not in ([], ["--check"]):
        sys.exit(__doc__)
    text, head, tail = split_notices()
    new = head + table() + tail
    if new == text:
        print("依赖清单与 Cargo.lock 一致")
    elif args:
        sys.exit("THIRD-PARTY-NOTICES.md 的依赖清单已过期，运行 scripts/third-party.py 重新生成")
    else:
        NOTICES.write_text(new, encoding="utf-8")
        print("已更新 THIRD-PARTY-NOTICES.md 的依赖清单")


main(sys.argv[1:])
