#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
deploy_workshop.py —— 把 TMOP 的 Windows x64 release 构建发布到本地 workshop。

命名与 C:\\workshop 的其它项目一致：

    构建前：把 Cargo.toml 里 [package] 的 patch 位 +1（0.23.0 -> 0.23.1），
            这样接下来的 cargo build 带上的版本号和目录名一致；
    构建：  cargo build --release（只构建本机的 Windows x64 目标，不碰 ARM64/其它平台）；
    部署：  把 target\\release\\TMOP.exe 复制成
            C:\\workshop\\tmop-<版本>\\TMOP-windows-x64.exe，
            并让产物自报版本，确认目录名和二进制内的版本一致。

用法：

    py tools/deploy_workshop.py                 # bump + build + deploy
    py tools/deploy_workshop.py --bump-only     # 只推进版本号（just 配方分步时用）
    py tools/deploy_workshop.py --no-bump       # 用当前版本号 build + deploy
    py tools/deploy_workshop.py --no-bump --no-build   # 只复制已有的 release 产物

    just deploy-workshop                        # 等价的 just 配方
"""
import argparse
import os
import platform
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)

CARGO_TOML = os.path.join(ROOT, "Cargo.toml")
CARGO_LOCK = os.path.join(ROOT, "Cargo.lock")
BINARY = os.path.join(ROOT, "target", "release", "TMOP.exe")

WORKSHOP = r"C:\workshop"
APP_NAME = "tmop"
EXE_NAME = "TMOP-windows-x64.exe"
RUNNING_NAMES = ("TMOP.exe", "TMOP-windows-x64.exe")


# ---------------- 版本号 ----------------

def package_version_span(text):
    """[package] 段里 version 的值区间；不能全局搜，依赖的 version 字段会干扰。"""
    section = re.search(r"(?ms)^\[package\][ \t]*\r?$(.*?)(?=^\[|\Z)", text)
    if not section:
        raise SystemExit("Cargo.toml 里找不到 [package] 段")
    body_start = section.start(1)
    found = re.search(r'(?m)^[ \t]*version[ \t]*=[ \t]*"([^"]+)"', section.group(1))
    if not found:
        raise SystemExit("Cargo.toml 的 [package] 段里找不到 version")
    return found.group(1), body_start + found.start(1), body_start + found.end(1)


def bump_patch(version):
    parts = version.split(".")
    if len(parts) != 3 or not all(p.isdigit() for p in parts):
        raise SystemExit(f"版本号不是 x.y.z 形式，无法推进 patch：{version!r}")
    parts[2] = str(int(parts[2]) + 1)
    return ".".join(parts)


def read_raw(path):
    with open(path, "r", encoding="utf-8", newline="") as fh:
        return fh.read()


def write_raw(path, text):
    with open(path, "w", encoding="utf-8", newline="") as fh:
        fh.write(text)


def current_version():
    text = read_raw(CARGO_TOML)
    return package_version_span(text)[0]


def bump_in_file():
    text = read_raw(CARGO_TOML)
    base, start, end = package_version_span(text)
    new = bump_patch(base)
    write_raw(CARGO_TOML, text[:start] + new + text[end:])
    return base, new


# ---------------- 平台 ----------------

def check_windows_x64():
    """本机必须就是 Windows x64：只构建这个平台，不生成 ARM64/其它目标。"""
    if sys.platform != "win32":
        raise SystemExit(f"只支持 Windows x64 部署，当前平台是 {sys.platform}")
    machine = platform.machine().lower()
    if machine not in ("amd64", "x86_64"):
        raise SystemExit(f"只支持 Windows x64 部署，当前架构是 {platform.machine()}")
    host = rustc_host()
    if host != "x86_64-pc-windows-msvc":
        raise SystemExit(f"期望 Rust host 为 x86_64-pc-windows-msvc，实际是 {host}")


def rustc_host():
    proc = subprocess.run(["rustc", "-vV"], capture_output=True, text=True, timeout=30)
    match = re.search(r"(?m)^host:\s*(\S+)$", proc.stdout)
    return match.group(1) if match else "unknown"


def build_release():
    print("[build] cargo build --release（Windows x64）…")
    result = subprocess.run(["cargo", "build", "--release"], cwd=ROOT)
    if result.returncode != 0:
        raise SystemExit("cargo build --release 失败")


# ---------------- 自检 / 运行中实例 ----------------

def exe_reports_version(exe_path, version):
    """让刚部署的 exe 自报版本（`tmop <version>`），目录名以此为准。"""
    try:
        proc = subprocess.run([exe_path, "--version"], capture_output=True, timeout=20)
    except Exception:
        return False
    output = (proc.stdout or b"") + (proc.stderr or b"")
    return re.search(rb"tmop\s+" + re.escape(version.encode("ascii")) + rb"\b", output) is not None


def running_pids():
    """正在运行的 TMOP 进程（只读探测；中文系统按原始字节扫 ASCII）。"""
    pids = []
    for name in RUNNING_NAMES:
        try:
            proc = subprocess.run(
                ["tasklist", "/FI", "IMAGENAME eq " + name, "/FO", "CSV", "/NH"],
                capture_output=True,
                timeout=20,
            )
            pids.extend(int(pid) for pid in re.findall(rb'"' + re.escape(name.encode("ascii")) + rb'","(\d+)"', proc.stdout))
        except Exception:
            pass
    return sorted(pids)


# ---------------- 部署 ----------------

def deploy(version):
    if not os.path.isfile(BINARY):
        raise SystemExit(f"构建产物不存在：{BINARY}\n请先运行 cargo build --release")
    if os.path.getmtime(BINARY) < os.path.getmtime(CARGO_TOML):
        print("[warn] target\\release\\TMOP.exe 比 Cargo.toml 还旧，这次可能没有真正重建。")

    target = os.path.join(WORKSHOP, f"{APP_NAME}-{version}")
    if os.path.isdir(target):
        shutil.rmtree(target)
    os.makedirs(target, exist_ok=True)
    dest = os.path.join(target, EXE_NAME)
    shutil.copy2(BINARY, dest)

    print("[done] deploy-workshop 完成：")
    print(f"  {dest}")

    if not exe_reports_version(dest, version):
        print(f"[warn] 产物没有自报版本 {version}，目录名与二进制内的版本可能对不上。")

    pids = running_pids()
    if pids:
        print(f"[note] 检测到 {len(pids)} 个 TMOP 进程仍在运行（pid {', '.join(map(str, pids))}）。")
        print("       它跑的是旧目录里的那份；需要切换时先退出旧实例，再启动：")
        print(f"       {dest}")


def main():
    parser = argparse.ArgumentParser(description="Deploy TMOP's Windows x64 release build to C:\\workshop")
    parser.add_argument("--bump-only", action="store_true", help="只推进 Cargo.toml 的 patch 版本号并退出")
    parser.add_argument("--no-bump", action="store_true", help="不推进版本号")
    parser.add_argument("--no-build", action="store_true", help="不运行 cargo build，直接复制已有产物")
    args = parser.parse_args()

    check_windows_x64()

    if args.bump_only:
        base, new = bump_in_file()
        print(f"[ver] 版本号: {base} -> {new}（已写回 Cargo.toml）")
        return 0

    version = current_version()
    if not args.no_bump:
        base, version = bump_in_file()
        print(f"[ver] 版本号: {base} -> {version}（已写回 Cargo.toml）")
    else:
        print(f"[ver] 使用当前版本号 {version}")

    if not args.no_build:
        build_release()
    deploy(version)
    return 0


if __name__ == "__main__":
    sys.exit(main())
