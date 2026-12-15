"""Local Chinese-CLIP encoder. Only the vector cache is writable."""
import json
import os
from pathlib import Path
import sqlite3
import sys
import unicodedata

os.environ["OPENBLAS_NUM_THREADS"] = "1"
import numpy as np
import onnxruntime as ort
from PIL import Image, ImageOps

root = Path(sys.argv[1])
# U+2028 is a vocabulary entry, not a row separator. Preserve BERT token IDs.
vocab = {t: i for i, t in enumerate((root / "vocab.txt").read_text("utf8").rstrip("\n").split("\n"))}
if len(vocab) != 21128 or vocab.get("我") != 2769:
    raise ValueError("Chinese-CLIP vocabulary mismatch")
sessions = {}
options = ort.SessionOptions()
options.intra_op_num_threads = 2
options.inter_op_num_threads = 1
options.add_session_config_entry("session.intra_op.allow_spinning", "0")
options.enable_cpu_mem_arena = False


def model(kind):
    if kind not in sessions:
        sessions[kind] = ort.InferenceSession(str(root / (kind+".onnx")), options,
                                              providers=["CPUExecutionProvider"])
    return sessions[kind]


def encode(kind, inputs):
    vector = model(kind).run(None, inputs)[0].reshape(512).astype(np.float32)
    norm = np.linalg.norm(vector)
    if not np.isfinite(norm) or norm <= 0:
        raise ValueError("Invalid embedding")
    return vector / norm


def image_embedding(path):
    with Image.open(path) as im:
        if im.width * im.height > 64_000_000:
            raise ValueError("too large")
        im = ImageOps.exif_transpose(im).convert("RGB")
        pixels = np.asarray(im.resize((224, 224), Image.Resampling.BICUBIC)) / 255.
    pixels = (pixels - [0.48145466, 0.4578275, 0.40821073]) / [0.26862954, 0.26130258, 0.27577711]
    return encode("vision", {model("vision").get_inputs()[0].name:
                             pixels.transpose(2, 0, 1)[None].astype(np.float32)})


def wordpieces(word):
    result = []
    start = 0
    while start < len(word):
        for end in range(len(word), start, -1):
            token = ("##" if start else "") + word[start:end]
            if token in vocab:
                result.append(vocab[token])
                start = end
                break
        else:
            return [vocab["[UNK]"]]
    return result


def tokenize(text):
    words = []
    word = ""
    for ch in unicodedata.normalize("NFD", text[:256].lower()) + " ":
        if unicodedata.category(ch) == "Mn":
            continue
        if ch.isspace() or not ch.isalnum() or "\u3400" <= ch <= "\u9fff":
            if word:
                words.extend(wordpieces(word))
                word = ""
            if not ch.isspace():
                words.append(vocab.get(ch, vocab["[UNK]"]))
        else:
            word += ch
    return [vocab["[CLS]"], *words[:50], vocab["[SEP]"]]


def text_embedding(text):
    tokens = tokenize(text)
    ids = np.array([tokens + [0]*(52-len(tokens))], dtype=np.int64)
    values = {"input_ids": ids, "attention_mask": (ids != 0).astype(np.int64),
              "token_type_ids": np.zeros_like(ids)}
    return encode("text", {i.name: values[i.name] for i in model("text").get_inputs()})


def eligible(path, roots, excluded):
    return any(path.is_relative_to(r) and
               not any(part.casefold() in excluded for part in path.relative_to(r).parts[:-1])
               for r in roots)


def sync(cfg):
    global pending, total, failed
    dirs = [Path(d) for d in cfg["dirs"] if Path(d).is_absolute()]
    roots = [Path(d) for d in cfg["roots"] if Path(d).is_absolute()]
    excluded = {s.casefold() for s in cfg["exclude"]}
    db = sqlite3.connect(Path(cfg["db"]).as_uri()+"?mode=ro", uri=True)
    try:
        rows = db.execute("""SELECT path,mtime_ns,size FROM files WHERE is_dir=0
            AND ext IN ('png','jpg','jpeg','webp') ORDER BY mtime_ns DESC""")
        files = {p: (t, n) for p, t, n in rows if any(Path(p).is_relative_to(d) for d in dirs)
                 and eligible(Path(p), roots, excluded)}
    finally:
        db.close()
    total = len(files)
    failed = 0
    stale = []
    for path, t, n, missing in cache.execute("SELECT path,mtime,size,v IS NULL FROM vectors"):
        if files.get(path) == (t, n):
            del files[path]
            failed += missing
        else:
            stale.append((path,))
    with cache:
        cache.executemany("DELETE FROM vectors WHERE path=?", stale)
    pending = list(reversed(list(files.items())))


def unchanged(path, t, n):
    try:
        st = os.stat(path)
        return st.st_mtime_ns == t and st.st_size == n
    except OSError:
        return False


def step():
    global failed
    model("vision")
    batch = []
    for _ in range(min(3, len(pending))):
        path, (t, n) = pending.pop()
        if not unchanged(path, t, n):
            failed += 1
            continue
        try:
            vector = image_embedding(path).tobytes() if n <= 40*1024**2 else None
        except (OSError, ValueError, Image.DecompressionBombError, SyntaxError):
            vector = None
        if not unchanged(path, t, n):
            failed += 1
            continue
        failed += vector is None
        batch.append((path, t, n, vector))
    with cache:
        cache.executemany("INSERT OR REPLACE INTO vectors VALUES(?,?,?,?)", batch)


def search(req):
    query = text_embedding(req["query"])
    scope = req["scope"]
    exts = req["exts"]
    best = []
    rows = cache.execute("SELECT path,mtime,size,v FROM vectors WHERE v IS NOT NULL")
    while chunk := rows.fetchmany(512):
        scores = np.frombuffer(b"".join(row[3] for row in chunk), np.float32).reshape(-1,512) @ query
        for (path,t,n,_), score in zip(chunk,scores):
            if scope and not Path(path).is_relative_to(scope):
                continue
            if exts and Path(path).suffix[1:].lower() not in exts:
                continue
            best.append((float(score),path,t,n))
        best = sorted(best,reverse=True)[:30]
    return [(p,s) for s,p,t,n in best if unchanged(p,t,n)]


if __name__ == "__main__":
    if len(sys.argv) == 2:
        print(text_embedding("猫咪").shape, model("vision").get_inputs()[0].name)
        sys.exit()
    cache = sqlite3.connect(sys.argv[2])
    cache.execute("CREATE TABLE IF NOT EXISTS vectors(path TEXT PRIMARY KEY,mtime INTEGER,size INTEGER,v BLOB)")
    pending = []
    total = failed = 0
    for line in sys.stdin:
        req = json.loads(line)
        hits = []
        if "db" in req:
            sync(req)
        elif "query" in req:
            hits = search(req)
        elif pending:
            step()
        print(json.dumps(dict(total=total,pending=len(pending),failed=failed,hits=hits)),flush=True)
