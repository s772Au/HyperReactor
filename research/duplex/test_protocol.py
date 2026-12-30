"""Protocol and artifact checks. No network or physical device is used."""

import base64
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import wave

from PIL import Image
import torch

from av_task import HEIGHT, RATE, SAMPLES, WIDTH, Policy
from judge import batches, generate
from serve import decode, load_policy, serve


def url(mime, data):
    return f"data:{mime};base64," + base64.b64encode(data.getvalue()).decode("ascii")


def window():
    frame = io.BytesIO()
    Image.new("L", (WIDTH, HEIGHT), color=55).save(frame, format="PNG")
    sound = io.BytesIO()
    with wave.open(sound, "wb") as file:
        file.setparams((1, 2, RATE, SAMPLES, "NONE", ""))
        file.writeframes(bytes(SAMPLES * 2))
    return {"id": 17, "frames": [url("image/png", frame)], "audio": url("audio/wav", sound)}


class ProtocolTests(unittest.TestCase):
    def test_silent_first_frame_is_held_and_reply_is_correlated(self):
        result = io.StringIO()
        serve(io.StringIO(json.dumps(window()) + "\n"), result, None, "cpu")
        self.assertEqual(json.loads(result.getvalue()), {"id": 17, "action": "hold"})

    def test_missing_pcm_or_frame_mismatch_cannot_drive_a_decision(self):
        fixture = window()
        for frames, audio in (([], fixture["audio"]), (fixture["frames"] * 2, fixture["audio"]),
                              (fixture["frames"], ""), (["external"], fixture["audio"])):
            with self.subTest(frames=len(frames), sound=bool(audio)), self.assertRaises(ValueError):
                decode(frames, audio)

    @patch("judge.N", 4)
    def test_archive_and_weight_round_trip(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "frozen.npz"
            generate(path)
            with self.assertRaises(FileExistsError):
                generate(path)
            batch, = batches(path, "cpu")
            self.assertEqual(batch.screen.shape[0], 4)
            saved = Path(folder) / "saved.pt"
            model = Policy(8).eval()
            model.start_bright()
            torch.save({"hidden": 8, "state": model.state_dict()}, saved)
            loaded = load_policy(saved, "cpu")
            torch.testing.assert_close(loaded(batch.screen, batch.sound), model(batch.screen, batch.sound))


if __name__ == "__main__":
    unittest.main()
