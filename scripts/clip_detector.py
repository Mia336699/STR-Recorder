"""Private STR worker for local Nevermore Big body detection."""
import argparse
import ast
import json
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import numpy as np
import onnxruntime as ort

TARGET_CLASSES = {
    "breasts": {"female_breast_exposed"},
    "genitals": {"penis_exposed", "vagina_exposed"},
}
LABELS = sorted(TARGET_CLASSES)
SIDE = 640
THRESHOLD = 0.15


class Detector:
    def __init__(self, directory):
        options = ort.SessionOptions()
        options.intra_op_num_threads = 4
        self.session = ort.InferenceSession(
            str(directory / "det_v2_big_640.onnx"), options,
            providers=["CPUExecutionProvider"],
        )
        model_input, = self.session.get_inputs()
        if model_input.type != "tensor(float)" or model_input.shape != [1, 3, SIDE, SIDE]:
            raise ValueError("Unexpected Nevermore input format")
        self.input_name = model_input.name
        names = ast.literal_eval(self.session.get_modelmeta().custom_metadata_map["names"])
        self.indices = {
            label: sorted(index + 4 for index, name in names.items() if name in classes)
            for label, classes in TARGET_CLASSES.items()
        }
        if any(len(self.indices[label]) != len(classes) for label, classes in TARGET_CLASSES.items()):
            raise ValueError("Missing Nevermore body classes")
        self.predict(np.zeros((1, SIDE, SIDE, 3), dtype=np.uint8))

    def predict(self, frames):
        result = []
        for frame in frames:
            tensor = np.ascontiguousarray(
                frame[:, :, ::-1].transpose(2, 0, 1)[None], dtype=np.float32
            ) / 255.0
            # Output is four box coordinates followed by per-class scores.
            predictions, = self.session.run(None, {self.input_name: tensor})
            scores = predictions[0]
            result.append([
                label for label, indices in self.indices.items()
                if np.any(scores[indices] >= THRESHOLD)
            ])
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
    server.models = Detector(args.model_dir)
    server.slots = threading.BoundedSemaphore(4)
    print(json.dumps({"port": server.server_port, "labels": LABELS}), flush=True)

    def monitor_parent():
        sys.stdin.buffer.read()
        server.shutdown()

    threading.Thread(target=monitor_parent, daemon=True).start()
    server.serve_forever()
