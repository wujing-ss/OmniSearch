"""Fetch verified Chinese-CLIP B/16 ONNX weights without sending user content."""
from concurrent.futures import ThreadPoolExecutor
import hashlib
import os
from pathlib import Path
import subprocess
import sys

root = Path(sys.argv[1])
curl = Path(os.environ["SystemRoot"]) / "System32/curl.exe"
repo = "felixdu/chinese-clip-vit-base-patch16-onnx/resolve/main/"
assets = [
    ("vocab.txt", "OFA-Sys/chinese-clip-vit-base-patch16/resolve/main/vocab.txt", 109540, "45bbac6b341c319adc98a532532882e91a9cefc0329aa57bac9ae761c27b291c"),
    ("vision.onnx", repo+"cn_clip_vision.onnx", 345839119, "980020bf226e528a202de26c6a6186df125b74c612b09cfcd797a082e046b628"),
    ("text.onnx", repo+"cn_clip_text.onnx", 409585120, "5ddc2d8971b09acda8063048003d18cca9b587f089a1c0a4df7d35624bd0fcea"),
]


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def install(name, path, size, sha):
    target = root / name
    if target.exists() and digest(target) == sha:
        return
    partial = root / (name+".download")
    step = 8*1024*1024

    def fetch(start):
        end = min(start+step, size)
        part = root / f"{name}.{start}"
        if not part.exists() or part.stat().st_size != end-start:
            for host in ("hf-mirror.com", "huggingface.co", "hf-mirror.com"):
                result = subprocess.run([curl, "-q", "-fsSL", "--proto", "=https",
                                         "--connect-timeout", "8", "--max-time", "90",
                                         "--range", f"{start}-{end-1}", "-o", part,
                                         f"https://{host}/{path}"])
                if not result.returncode and part.stat().st_size == end-start:
                    break
            else:
                raise RuntimeError(f"download failed: {name} {start}")
        return part

    with ThreadPoolExecutor(5) as pool, partial.open("wb") as f:
        chunks = list(pool.map(fetch, range(0, size, step)))
        for chunk in chunks:
            f.write(chunk.read_bytes())
    valid = digest(partial) == sha
    for chunk in chunks:
        chunk.unlink()
    if not valid:
        raise RuntimeError("checksum mismatch: "+name)
    partial.replace(target)
    print(name, "OK", flush=True)


for asset in assets:
    install(*asset)
