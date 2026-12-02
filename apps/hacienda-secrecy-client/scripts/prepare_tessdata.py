#!/usr/bin/env python3
"""Stage checksum-pinned Tesseract language data for the offline desktop bundle."""

import hashlib
import os
import tempfile
import urllib.request
from pathlib import Path


REVISION = "87416418657359cb625c412a48b6e1d6d41c29bd"
ASSETS = {
    "eng.traineddata": (4_113_088, "7d4322bd2a7749724879683fc3912cb542f19906c83bcc1a52132556427170b2"),
    "fra.traineddata": (1_130_365, "ced037562e8c80c13122dece28dd477d399af80911a28791a66a63ac1e3445ca"),
}
DESTINATION = Path(__file__).resolve().parents[1] / "src-tauri" / "resources" / "tessdata"


def matches(path: Path, size: int, digest: str) -> bool:
    if not path.is_file() or path.stat().st_size != size:
        return False
    hasher = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            hasher.update(chunk)
    return hasher.hexdigest() == digest


def download(name: str, size: int, digest: str) -> None:
    target = DESTINATION / name
    if matches(target, size, digest):
        print(f"Verified cached {name}")
        return

    url = f"https://raw.githubusercontent.com/tesseract-ocr/tessdata_fast/{REVISION}/{name}"
    with urllib.request.urlopen(url, timeout=60) as response:
        data = response.read(size + 1)
    actual = hashlib.sha256(data).hexdigest()
    if len(data) != size or actual != digest:
        raise SystemExit(f"Integrity check failed for {name}: size={len(data)} sha256={actual}")

    DESTINATION.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(prefix=f".{name}.", dir=DESTINATION)
    try:
        with os.fdopen(fd, "wb") as output:
            output.write(data)
            output.flush()
            os.fsync(output.fileno())
        os.replace(temporary, target)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)
    print(f"Staged {name} ({size} bytes, sha256 {digest})")


def main() -> None:
    for name, (size, digest) in ASSETS.items():
        download(name, size, digest)
    (DESTINATION / "NOTICE.txt").write_text(
        "eng.traineddata and fra.traineddata are from tesseract-ocr/tessdata_fast "
        f"at {REVISION}. These model files are distributed under Apache License 2.0; "
        "see https://www.apache.org/licenses/LICENSE-2.0.\n",
        encoding="utf-8",
    )


if __name__ == "__main__":
    main()
