"""Offline checks for the synthetic task, causal policy and scorer."""

import unittest

import torch

from av_task import (
    FOLLOW, HOLD, LEFT, REVERSE, RIGHT, SILENCE, STOP, Episode, Policy,
    reference, simulate, targets,
)
from train import measure


class TaskTests(unittest.TestCase):
    def test_hold_until_a_cue_and_keep_stop_during_silence(self):
        x = torch.tensor([[5, 6, 7, 7, 8, 9, 10, 9, 8, 9]])
        commands = torch.tensor([[
            SILENCE, SILENCE, FOLLOW, SILENCE, REVERSE,
            SILENCE, STOP, SILENCE, FOLLOW, REVERSE,
        ]])
        self.assertEqual(
            targets(x, commands).tolist(),
            [[HOLD, HOLD, RIGHT, HOLD, LEFT, LEFT, HOLD, HOLD, LEFT, LEFT]],
        )

    def test_explicit_algorithm_recovers_shifted_sensor_stream(self):
        for shifted in (False, True):
            episode = simulate(128, torch.Generator().manual_seed(83), shifted=shifted)
            self.assertTrue(torch.equal(reference(episode.screen, episode.sound), episode.target))

    def test_prefix_predictions_are_independent_of_the_future(self):
        episode = simulate(8, torch.Generator().manual_seed(91))
        model = Policy(16).eval()
        with torch.inference_mode():
            v, a = episode.screen, episode.sound
            expected = model(v, a)
            for t in range(1, a.size(1)):
                actual = model(v[:, :t], a[:, :t])
                torch.testing.assert_close(actual, expected[:, :t])

    def test_distinguish_false_actions_from_misses_and_reversals(self):
        cue = torch.tensor([[FOLLOW, SILENCE, STOP, FOLLOW, SILENCE]])
        truth = torch.tensor([[HOLD, LEFT, HOLD, RIGHT, RIGHT]])
        guess = torch.tensor([[HOLD, RIGHT, RIGHT, HOLD, RIGHT]])
        counts = measure(guess, Episode(torch.empty(0), torch.empty(0), cue, truth))
        self.assertEqual(counts["errors"], 3)
        for name in ("missed_moves", "wrong_direction", "false_moves",
                     "interruptions", "ignored_interruptions", "memory_errors"):
            self.assertEqual(counts[name], 1, name)


if __name__ == "__main__":
    unittest.main()
