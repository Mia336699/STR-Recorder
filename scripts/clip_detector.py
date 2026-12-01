"""Private STR worker for local NudeNet and quantized JoyTag inference."""
import argparse
import json
import sys
import threading
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import numpy as np
import onnxruntime as ort
from nudenet import NudeDetector

BODY = {"FEMALE_BREAST_EXPOSED": "breast", "FEMALE_GENITALIA_EXPOSED": "vulva",
        "MALE_GENITALIA_EXPOSED": "male_genitals"}
ACTIONS = {"fellatio": "oral", "cunnilingus": "oral", "vaginal": "intercourse",
           "anal": "intercourse", "masturbation": "masturbation",
           "female_masturbation": "masturbation", "male_masturbation": "masturbation"}
LABELS = sorted(set(BODY.values()) | set(ACTIONS.values()))
MEAN = np.array([0.48145466, 0.45782750, 0.40821073], dtype=np.float32)
STD = np.array([0.26862954, 0.26130258, 0.27577711], dtype=np.float32)
SIDE = 448


class Models:
    def __init__(self, directory):
        self.nude = NudeDetector()
        options = ort.SessionOptions()
        options.intra_op_num_threads = 4
        self.joy = ort.InferenceSession(str(directory / "joytag-Q8_0.onnx"), options,
                                        providers=["CPUExecutionProvider"])
        tags = (directory / "top_tags.txt").read_text().splitlines()
        if self.joy.get_outputs()[0].shape[-1] != len(tags):
            raise ValueError("JoyTag label count mismatch")
        self.indices = [(tags.index(tag), label) for tag, label in ACTIONS.items()]
        blank = np.zeros((1, SIDE, SIDE, 3), dtype=np.uint8)
        self.predict(blank)

    def actions(self, frames):
        rgb = frames[..., ::-1].astype(np.float32) / 255.0
        tensor = np.ascontiguousarray(((rgb - MEAN) / STD).transpose(0, 3, 1, 2))
        logits = self.joy.run(None, {"input": tensor})[0]
        # logit >= 0 is equivalent to sigmoid(logit) >= 0.5.
        return [{label for idx, label in self.indices if row[idx] >= 0} for row in logits]

    def predict(self, frames):
        result = []
        with ThreadPoolExecutor(max_workers=1) as pool:
            for start in range(0, len(frames), 4):
                batch = frames[start:start + 4]
                actions = pool.submit(self.actions, batch)
                bodies = self.nude.detect_batch(list(batch))
                for detected, tags in zip(bodies, actions.result(), strict=True):
                    tags.update(BODY[d["class"]] for d in detected
                                if d["class"] in BODY and d["score"] >= 0.5)
                    result.append(sorted(tags))
        return result



class Handler(BaseHTTPRequestHandler):
    def reply(self, status, value):
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        if self.headers.get("Origin") or self.headers.get("Host") != f"127.0.0.1:{self.server.server_port}":
            return self.reply(403, "Local recorder requests only")
        if self.path != "/pixels":
            return self.reply(404, "Unknown route")
        if not self.server.slots.acquire(blocking=False):
            return self.reply(503, "Detector busy")
        try:
            size = int(self.headers.get("Content-Length", 0))
            if not 0 < size <= 4 * SIDE * SIDE * 3 or size % (SIDE * SIDE * 3):
                return self.reply(413, "Invalid frame batch size")
            self.connection.settimeout(12)
            frames = np.frombuffer(self.rfile.read(size), np.uint8).reshape(-1, SIDE, SIDE, 3)
            self.reply(200, self.server.models.predict(frames))
        except (ValueError, OSError, RuntimeError) as error:
            self.log_error("%s", error)
            self.reply(503, str(error))
        finally:
            self.server.slots.release()

    def log_request(self, *args):
        pass


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model_dir", type=Path)
    args = parser.parse_args()
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.models = Models(args.model_dir)
    server.slots = threading.BoundedSemaphore(4)
    print(json.dumps({"port": server.server_port, "labels": LABELS}), flush=True)

    def monitor_parent():
        sys.stdin.buffer.read()
        server.shutdown()

    threading.Thread(target=monitor_parent, daemon=True).start()
    server.serve_forever()
