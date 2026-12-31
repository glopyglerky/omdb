#!/usr/bin/env python3
"""Run a complete recipe in a disposable rootless OCI bundle."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
GIB = 1 << 30
TOOLS = """ar as bash c++ cc clang clang++ cmake env g++ gcc ld make ninja
           perl pkg-config python python3 ranlib sh strip""".split()


def prepare(work: Path) -> None:
    """Stage source inputs only. Never bind a checkout or Cargo home into the guest."""
    source = work / "source"
    source.mkdir()
    for name in ("src", "tests", "examples", "crates", "docs"):
        if (ROOT / name).is_dir():
            shutil.copytree(ROOT / name, source / name, symlinks=True,
                            ignore=shutil.ignore_patterns(".git", "target", ".venv", "__pycache__"))
    for name in ("Cargo.toml", "build.rs", "README.md", "CHANGELOG.md", "LICENSE-APACHE",
                 "LICENSE-MIT", "clippy.toml", "rust-toolchain", "justfile"):
        shutil.copyfile(ROOT / name, source / name, follow_symlinks=False)
    if (ROOT / "Cargo.lock").is_file():
        shutil.copyfile(ROOT / "Cargo.lock", source / "Cargo.lock", follow_symlinks=False)
    else:
        subprocess.run(["cargo", "generate-lockfile"], cwd=source, check=True)
    (source / ".cargo").mkdir()
    with (source / ".cargo/config.toml").open("xb") as config:
        subprocess.run(["cargo", "vendor", "--locked", "--versioned-dirs", "vendor"],
                       cwd=source, stdout=config, check=True)
    for name in ("target", "state", "scratch", "rootfs/usr/bin"):
        (work / name).mkdir(parents=True)
    root = work / "rootfs"
    (root / "bin").symlink_to("usr/bin")
    for directory in ("lib", "lib64", "usr/lib64"):
        if Path("/" + directory).is_symlink():
            (root / directory).symlink_to(os.readlink("/" + directory))
    subprocess.run(["youki", "spec", "--rootless"], cwd=work, check=True)


def sandbox(work: Path, command: list[str], *, limited: bool = False) -> None:
    config = work / "config.json"
    spec = json.loads(config.read_text())
    spec["root"] = {"path": "rootfs", "readonly": True}
    memory = (4 if limited else 8) * GIB
    # Fail closed if the host has not delegated the controllers to this user.
    guarded = ["/bin/sh", "-ec", """
        read -r memory < /sys/fs/cgroup/memory.max
        read -r tasks < /sys/fs/cgroup/pids.max
        test "$memory" = "$1" && test "$tasks" = 2048 || exit 125
        shift
        exec "$@"
    """, "limits", str(memory), *command]
    spec["process"].update(terminal=False, cwd="/workspace", args=guarded,
                           capabilities={}, noNewPrivileges=True, env=[
        "PATH=/rust/bin:/usr/bin", "HOME=/tmp", "CARGO_HOME=/tmp/cargo",
        "CARGO_NET_OFFLINE=true", "CARGO_TARGET_DIR=/target", "CARGO_BUILD_JOBS=4",
        "RUST_BACKTRACE=1", "REDB_BENCHMARK_DIR=/scratch",
    ])
    linux = spec["linux"]
    linux["resources"] = {"memory": {"limit": memory},
                          "pids": {"limit": 2048}}
    linux["namespaces"] = [{"type": kind} for kind in
                           ("pid", "ipc", "uts", "mount", "cgroup", "user", "network")]

    def bind(src: Path, dest: str, writable: bool = False) -> None:
        spec["mounts"].append(dict(type="bind", source=str(src.resolve(strict=True)),
                                   destination=dest,
                                   options=["bind", "nosuid", "nodev", "rw" if writable else "ro"]))

    for name in ("/usr/lib", "/usr/lib64", "/usr/libexec", "/usr/include", "/lib", "/lib64"):
        if Path(name).is_dir() and not Path(name).is_symlink():
            bind(Path(name), name)
    for tool in TOOLS:
        path = Path("/usr/bin") / tool
        if path.is_file():
            bind(path, str(path))
    bind(Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()), "/rust")
    bind(work / "source", "/workspace")
    bind(work / "target", "/target", writable=not limited)
    # Benchmark the selected filesystem, not a RAM-backed emulation of it.
    bind(work / "scratch", "/scratch", writable=True)
    spec["mounts"].append(dict(type="tmpfs", source="tmpfs", destination="/tmp",
                               options=["nosuid", "nodev", "size=2g", "mode=1777"]))
    original = config.read_bytes()
    try:
        config.write_text(json.dumps(spec))
        subprocess.run(["youki", "-r", str(work / "state"), "run", "-b", str(work),
                        work.name], check=True)
    finally:
        config.write_bytes(original)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("recipe", choices=["check", "check-all", "build", "build-all",
                                           "test", "test-all", "bench", "bench-limited", "probe"])
    parser.add_argument("bench", nargs="?")
    args = parser.parse_args()
    if args.recipe.startswith("bench") != bool(args.bench) or (
            args.bench and not re.fullmatch(r"[A-Za-z0-9_]+", args.bench)):
        parser.error("expected one benchmark target for benchmark recipes only")
    os.chdir(ROOT)
    if os.geteuid() == 0:
        parser.error("use an unprivileged user")
    if subprocess.check_output(["rustc", "--version"], text=True).split()[1] != (
            ROOT / "rust-toolchain").read_text().strip():
        parser.error("pinned Rust toolchain required")
    with tempfile.TemporaryDirectory(prefix="redb-") as tmp:
        work = Path(tmp).resolve()
        prepare(work)
        if args.recipe == "probe":
            sandbox(work, ["/bin/sh", "-ec", """
                test ! -e /workspace/.git
                test ! -e /root/.cargo
                test ! -w /workspace/Cargo.toml
                test -w /tmp && test -w /scratch && test -w /target
                while read -r interface rest; do
                    case "$interface" in lo:) ;; *:) exit 1 ;; esac
                done < /proc/net/dev
                while read -r field value; do
                    case "$field" in
                        CapEff:) test "$value" = 0000000000000000 ;;
                        NoNewPrivs:) test "$value" = 1 ;;
                    esac
                done < /proc/self/status
                echo first > /target/probe
            """])
            sandbox(work, ["/bin/sh", "-ec", """
                test ! -w /target/probe
                read -r value < /target/probe
                test "$value" = first
            """], limited=True)
            return
        all_crates = args.recipe.endswith("-all")
        flags = " --all" if all_crates else ""
        steps = ["cargo clippy --frozen --all-targets --all-features" + flags]
        if args.recipe.startswith("build") or args.recipe == "test-all":
            steps += ["cargo build --frozen --all-targets --all-features" + flags,
                      "cargo doc --frozen" + (" --all --no-deps" if all_crates else "")]
        if args.recipe.startswith("test"):
            steps.append("cargo test --frozen --all-features" + flags)
        if args.bench:
            steps.append('cargo bench --frozen -p redb-bench -p redb-bench-compare --bench "$1"'
                         + (" --no-run" if args.recipe == "bench-limited" else ""))
        sandbox(work, ["/bin/sh", "-ec", "\n".join(steps), "recipe", args.bench or ""])
        if args.recipe == "bench-limited":
            # This directory is new for each invocation. Reject ambiguous targets.
            (exe,) = [p.name for p in (work / "target/release/deps").iterdir()
                      if re.fullmatch(args.bench + "-[a-f0-9]+", p.name)]
            sandbox(work, ["/target/release/deps/" + exe], limited=True)


if __name__ == "__main__":
    main()
