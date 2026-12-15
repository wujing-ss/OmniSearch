"""Install pinned Windows x64 wheels in a private Python 3.12 environment."""
from concurrent.futures import ThreadPoolExecutor
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import venv

root = Path(sys.argv[1])
python = root / "Scripts/python.exe"
curl = Path(os.environ["SystemRoot"]) / "System32/curl.exe"


def fetch(row):
    url, sha = row.split()
    dest = Path(tmp) / url.split("/")[-1]
    for host in ("files.pythonhosted.org", "mirrors.cloud.tencent.com/pypi", "pypi.tuna.tsinghua.edu.cn"):
        request = url.replace("files.pythonhosted.org", host)
        proc = subprocess.run([curl, "-q", "-fsSL", "--proto", "=https", "--max-time",
                               "120", "--speed-limit", "32768", "--speed-time", "12", "--connect-timeout", "10", request, "-o", dest])
        if proc.returncode == 0 and hashlib.sha256(dest.read_bytes()).hexdigest() == sha:
            return str(dest)
    raise RuntimeError(dest.name)


manifest = sys.stdin.read().splitlines()
with tempfile.TemporaryDirectory() as tmp:
    with ThreadPoolExecutor(4) as pool:
        wheels = list(pool.map(fetch, manifest))
    venv.create(root, with_pip=True)
    subprocess.run([python, "-I", "-m", "pip", "--isolated", "install", "--no-index",
                    "--force-reinstall", *wheels], check=True)

