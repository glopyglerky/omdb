"""Run python3 tests/model/check.py /path/to/tla2tools.jar with TLC 1.8.

This checks the abstract transaction protocol for the bounds in Maintenance.cfg.
Real file writes and interruption points are exercised in maintenance_recovery.rs.
"""

from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def check(jar, model, expected=None):
    with tempfile.TemporaryDirectory() as work:
        shutil.copy(Path(__file__).with_name("Maintenance.cfg"), work)
        Path(work, "Maintenance.tla").write_text(model)
        result = subprocess.run(
            ["java", "-Xmx96m", "-XX:+UseSerialGC", "-cp", jar, "tlc2.TLC",
             "-workers", "1", "Maintenance"],
            cwd=work, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        if expected is None:
            if result.returncode or "No error has been found" not in result.stdout:
                raise RuntimeError(result.stdout)
            print(next(line for line in result.stdout.splitlines() if "distinct states found" in line))
        elif not result.returncode or f"Invariant {expected} is violated" not in result.stdout:
            raise RuntimeError(result.stdout)
        else:
            print(f"Rejected faulty transition with {expected}")


if __name__ == "__main__":
    jar = str(Path(sys.argv[1]).resolve(strict=True))
    model = Path(__file__).with_name("Maintenance.tla").read_text()
    check(jar, model)
    for old, new, invariant in [
        ("THEN pos + Limit ELSE N", "THEN N ELSE N", "Bounded"),
        ("destination' = destination \\cup batch", "destination' = destination", "AtomicMove"),
        ("k <= t}", "TRUE}", "SafeReuse"),
        ("length' = layout", "length' = 0", "SafeTrim"),
    ]:
        if model.count(old) != 1:
            raise ValueError(f"Expected one occurrence of {old}")
        check(jar, model.replace(old, new), invariant)
