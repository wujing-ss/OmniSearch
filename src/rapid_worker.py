"""JSON lines adapter. Keep stdout exclusively for OmniSearch."""
import json
import os
import sys
import re

pipe = sys.stdout
sys.stdout = sys.stderr
os.environ["OMP_NUM_THREADS"] = "2"
os.environ["OPENBLAS_NUM_THREADS"] = "1"
import cv2
import numpy as np
from PIL import Image, ImageOps
from rapidocr import RapidOCR

cv2.setNumThreads(1)
ocr = RapidOCR(params={
    "Global.log_level": "error",
    "Global.max_side_len": 3000,
    "EngineConfig.onnxruntime.intra_op_num_threads": 2,
    "EngineConfig.onnxruntime.inter_op_num_threads": 1,
})


def read(path):
    if os.path.getsize(path) > 40 * 1024 * 1024:
        raise ValueError("图片超过 40 MB")
    with Image.open(path) as src:
        if src.width * src.height > 64_000_000:
            raise ValueError("图片尺寸过大")
        src.draft("RGB", (3000, 3000))
        src.thumbnail((3000, 3000))
        image = ImageOps.exif_transpose(src)
        if "A" in image.getbands() or "transparency" in image.info:
            rgba = image.convert("RGBA")
            image = Image.new("RGB", rgba.size, "white")
            image.paste(rgba, mask=rgba.getchannel("A"))
        pixels = cv2.cvtColor(np.asarray(image.convert("RGB")), cv2.COLOR_RGB2BGR)
    result = ocr(pixels)
    lines = []
    if result.txts:
        for text, box in zip(result.txts, result.boxes, strict=True):
            text = re.sub(r"(?<=[\u3400-\u9fff])\s+(?=[\u3400-\u9fff])", "", text.strip())
            if text:
                points = np.clip(np.asarray(box) / image.size, 0, 1)
                bounds = np.concatenate((points.min(0), points.max(0))).tolist()
                lines.append(dict(text=text, bounds=bounds))
    return lines


for request in sys.stdin:
    try:
        reply = {"Ok": read(json.loads(request))}
    except (OSError, ValueError, Image.DecompressionBombError) as exc:
        reply = {"Err": {"Image": str(exc)}}
    print(json.dumps(reply, allow_nan=False), file=pipe, flush=True)
