"""Regression tests for detecting an anchored overlay without suppressing nearby hits."""
import unittest

import numpy as np

from clip_detector import Detector, decode_profile, orient, overlay_profile, still_present


class OverlayTests(unittest.TestCase):
    @staticmethod
    def pictures():
        # Gray processing bars sit outside the active video. Animate both the
        # graphic and the camera image while keeping the graphic's seams fixed.
        frames = np.full((12, 640, 640, 3), 114, dtype=np.uint8)
        for index, frame in enumerate(frames):
            picture = frame[140:500]
            picture[:] = 36 + index * 2
            graphic = picture[:124, :124]
            graphic[:] = (140 + index * 3, 205, 245 - index * 2)
            graphic[24 + index:78 + index, 28:98] = (225, 120, 185)
        return frames

    def test_recognizes_an_animated_panel_in_each_picture_corner(self):
        for corner in range(4):
            with self.subTest(corner=corner):
                frames = self.pictures()
                frames[:, 140:500] = orient(frames[:, 140:500], corner).copy()
                panels = decode_profile(overlay_profile(frames))
                self.assertEqual(len(panels), 1)
                self.assertEqual(panels[0][-1], corner)
                self.assertTrue(all(still_present(frame, panels[0]) for frame in frames))

    def test_does_not_learn_a_panel_that_moves(self):
        frames = self.pictures()
        for index, frame in enumerate(frames):
            frame[140:500] = np.roll(frame[140:500], index * 8, axis=1)
        self.assertEqual(decode_profile(overlay_profile(frames)), [])

    def test_preserves_simultaneous_hit_outside_the_panel_and_after_it_disappears(self):
        frames = self.pictures()
        panels = decode_profile(overlay_profile(frames))
        detector = Detector.__new__(Detector)
        detector.indices = {"breasts": [4], "genitals": [5]}
        predictions = np.array([
            [75, 300], [235, 260], [34, 40], [30, 35], [.92, 0], [0, .91],
        ])
        detector.infer = lambda frame: predictions
        self.assertEqual(detector.labels(frames[0], panels), ["genitals"])
        without_panel = frames[0].copy()
        without_panel[140:500] = 40
        self.assertEqual(detector.labels(without_panel, panels), ["breasts", "genitals"])


if __name__ == "__main__":
    unittest.main()
