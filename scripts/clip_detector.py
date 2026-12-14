"""Private STR worker for local Nevermore Big body detection."""
import argparse
import ast
import json
import sys
import threading
from contextlib import redirect_stdout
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
PROFILE_FRAMES = 12
MIN_PANEL = 32
EDGE_STEP = 3
EDGE_THRESHOLD = 20
PROFILE_HEADER_LIMIT = 512


def picture_bounds(frames):
    """Find the actual picture inside the gray FFmpeg letterbox."""
    picture = np.zeros((SIDE, SIDE), dtype=bool)
    for frame in frames:
        picture |= np.any(np.abs(frame.astype(np.int16) - 114) > 5, axis=2)
    rows = np.flatnonzero(picture.mean(axis=1) > .10)
    columns = np.flatnonzero(picture.mean(axis=0) > .10)
    if len(rows) < 100 or len(columns) < 100:
        return None
    return int(columns[0]), int(rows[0]), int(columns[-1] + 1), int(rows[-1] + 1)


def orient(frames, corner):
    if corner & 2:
        frames = np.flip(frames, axis=-3)
    if corner & 1:
        frames = np.flip(frames, axis=-2)
    return frames


def edge_mask(first, second):
    difference = np.abs(first.astype(np.int16) - second.astype(np.int16))
    return difference.mean(axis=-1) >= EDGE_THRESHOLD


def edge_peaks(strength, limit):
    candidates = []
    for index in np.argsort(strength[:limit - 1])[::-1]:
        boundary = int(index) + EDGE_STEP - 1
        if boundary < MIN_PANEL or strength[index] < .52:
            continue
        if all(abs(boundary - other) >= EDGE_STEP for other in candidates):
            candidates.append(boundary)
        if len(candidates) == 5:
            break
    return candidates


def corner_panel(frames):
    """Find a stable pair of edges that meet and end inside a picture corner."""
    max_x = min(220, int(frames.shape[2] * .34))
    max_y = min(220, int(frames.shape[1] * .50))
    if min(max_x, max_y) < MIN_PANEL:
        return None
    leading = frames[:, :max_y + 26, :max_x + 26]
    vertical = edge_mask(leading[:, :, EDGE_STEP:], leading[:, :, :-EDGE_STEP])
    horizontal = edge_mask(leading[:, EDGE_STEP:], leading[:, :-EDGE_STEP])
    xs = edge_peaks(vertical[:, 5:MIN_PANEL - 4].mean(axis=(0, 1)), max_x)
    ys = edge_peaks(horizontal[:, :, 5:MIN_PANEL - 4].mean(axis=(0, 2)), max_y)

    best = None
    for x in xs:
        for y in ys:
            xv, yh = x - EDGE_STEP + 1, y - EDGE_STEP + 1
            inside_v = vertical[:, 6:y - 6, xv].mean(axis=1)
            inside_h = horizontal[:, yh, 6:x - 6].mean(axis=1)
            outside_v = vertical[:, y + 4:y + 25, xv].mean(axis=1)
            outside_h = horizontal[:, yh, x + 4:x + 25].mean(axis=1)
            supported = (
                (inside_v >= .72) & (inside_h >= .72)
                & (inside_v - outside_v >= .30) & (inside_h - outside_h >= .30)
            )
            if supported.mean() < .75:
                continue
            quality = (float(supported.mean()), float((inside_v + inside_h).mean()))
            if best is None or quality > best[0]:
                best = quality, x, y
    return best[1:] if best else None


def overlay_profile(frames):
    bounds = picture_bounds(frames)
    if not bounds:
        return "[]"
    left, top, right, bottom = bounds
    picture = frames[:, top:bottom, left:right]
    panels = []
    for corner in range(4):
        size = corner_panel(orient(picture, corner))
        if not size:
            continue
        width, height = size
        x = right - width if corner & 1 else left
        y = bottom - height if corner & 2 else top
        panels.append((x, y, x + width, y + height, corner))
    return json.dumps(panels, separators=(",", ":"))


def decode_profile(header):
    if not header:
        return []
    if len(header) > PROFILE_HEADER_LIMIT:
        raise ValueError("Invalid overlay profile")
    panels = json.loads(header)
    if not isinstance(panels, list) or len(panels) > 4:
        raise ValueError("Invalid overlay profile")
    for panel in panels:
        left, top, right, bottom, corner = panel
        if not all(type(v) is int for v in panel) or not (
            0 <= left <= right - MIN_PANEL and right <= SIDE
            and 0 <= top <= bottom - MIN_PANEL and bottom <= SIDE and 0 <= corner < 4
        ):
            raise ValueError("Invalid overlay bounds")
    return panels


def still_present(frame, panel):
    """Recheck both seams so an overlay that disappears cannot hide real detections."""
    left, top, right, bottom, corner = panel
    x = left if corner & 1 else right
    y = top if corner & 2 else bottom
    if not (2 <= x < SIDE - 1 and 2 <= y < SIDE - 1):
        return False
    v = edge_mask(frame[top + 6:bottom - 6, x - 2], frame[top + 6:bottom - 6, x + 1])
    h = edge_mask(frame[y - 2, left + 6:right - 6], frame[y + 1, left + 6:right - 6])
    return v.mean() >= .55 and h.mean() >= .55


def inside_panel(panel, x, y):
    left, top, right, bottom, _ = panel
    return left <= x < right and top <= y < bottom


class Detector:
    def __init__(self, directory):
        options = ort.SessionOptions()
        options.intra_op_num_threads = 4
        model_path = str(directory / "det_v2_big_640.onnx")
        cpu_providers = ["CPUExecutionProvider"]
        if sys.platform == "darwin" and "CoreMLExecutionProvider" in ort.get_available_providers():
            try:
                # The recorder expects the first line on stdout to be its readiness message.
                with redirect_stdout(sys.stderr):
                    self.start_session(model_path, options, [
                        ("CoreMLExecutionProvider", {
                            "ModelFormat": "MLProgram",
                            "MLComputeUnits": "ALL",
                            "RequireStaticInputShapes": "1",
                        }),
                        *cpu_providers,
                    ])
            except Exception as error:
                print(f"Core ML startup failed, falling back to CPU: {error}", file=sys.stderr)
                self.start_session(model_path, options, cpu_providers)
        else:
            self.start_session(model_path, options, cpu_providers)

        names = ast.literal_eval(self.session.get_modelmeta().custom_metadata_map["names"])
        self.indices = {
            label: sorted(index + 4 for index, name in names.items() if name in classes)
            for label, classes in TARGET_CLASSES.items()
        }
        if any(len(self.indices[label]) != len(classes) for label, classes in TARGET_CLASSES.items()):
            raise ValueError("Missing Nevermore body classes")

    def start_session(self, model_path, options, providers):
        self.session = ort.InferenceSession(model_path, options, providers=providers)
        model_input, = self.session.get_inputs()
        if model_input.type != "tensor(float)" or model_input.shape != [1, 3, SIDE, SIDE]:
            raise ValueError("Unexpected Nevermore input format")
        self.input_name = model_input.name
        self.infer(np.zeros((SIDE, SIDE, 3), dtype=np.uint8))

    def infer(self, frame):
        tensor = np.ascontiguousarray(
            frame[:, :, ::-1].transpose(2, 0, 1)[None], dtype=np.float32
        ) / 255.0
        predictions, = self.session.run(None, {self.input_name: tensor})
        return predictions[0]

    def labels(self, frame, panels):
        prediction = self.infer(frame)
        verified = [panel for panel in panels if still_present(frame, panel)]
        accepted = []
        for label, indices in self.indices.items():
            scores = prediction[indices].max(axis=0)
            for box in np.flatnonzero(scores >= THRESHOLD):
                x, y = prediction[:2, box]
                if not any(inside_panel(panel, x, y) for panel in verified):
                    accepted.append(label)
                    break
        return accepted

    def predict(self, frames, panels=()):
        return [self.labels(frame, panels) for frame in frames]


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
        is_profile = self.path == "/overlay-profile"
        if not is_profile and self.path != "/pixels":
            return self.reply(404, "Unknown route")
        if not self.server.slots.acquire(blocking=False):
            return self.reply(503, "Detector busy")
        try:
            size = int(self.headers.get("Content-Length", 0))
            limit = PROFILE_FRAMES if is_profile else 4
            if not 0 < size <= limit * SIDE * SIDE * 3 or size % (SIDE * SIDE * 3):
                return self.reply(413, "Invalid frame batch size")
            self.connection.settimeout(12)
            frames = np.frombuffer(self.rfile.read(size), np.uint8).reshape(-1, SIDE, SIDE, 3)
            if is_profile:
                self.reply(200, overlay_profile(frames))
            else:
                panels = decode_profile(self.headers.get("X-STR-Overlay-Profile"))
                self.reply(200, self.server.models.predict(frames, panels))
        except (TypeError, ValueError, OSError, RuntimeError) as error:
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
