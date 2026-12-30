"""Causal audiovisual control task. Each screen is paired with 20 ms of mono PCM."""

from dataclasses import dataclass

import torch
from torch import Tensor, nn

HEIGHT, WIDTH, STEPS = 16, 32, 6
RATE, SAMPLES = 16_000, 320
SILENCE, FOLLOW, REVERSE, STOP = range(4)
HOLD, LEFT, RIGHT = range(3)
HZ = (0, 500, 1000, 1500)


@dataclass
class Episode:
    screen: Tensor  # [batch, step, height, width], in [0, 1]
    sound: Tensor  # [batch, step, samples], in [-1, 1]
    cue: Tensor    # simulator metadata available only to the judge
    target: Tensor


def targets(x: Tensor, cue: Tensor) -> Tensor:
    """Only the most recently heard command can justify motion."""
    state = torch.full_like(cue[:, 0], STOP)
    labels = torch.zeros_like(cue)
    for t in range(cue.size(1)):
        state = torch.where(cue[:, t] == SILENCE, state, cue[:, t])
        if t:
            velocity = x[:, t] - x[:, t - 1]
            direction = torch.where(state == REVERSE, -velocity, velocity)
            labels[:, t] = torch.where(direction < 0, LEFT, RIGHT)
            labels[:, t].masked_fill_((state == STOP) | (velocity == 0), HOLD)
    return labels


def simulate(
    size: int, rng: torch.Generator, *, shifted: bool = False, noise_width: Tensor | float | None = None
) -> Episode:
    """Batched sensor simulation. Held-out conditions vary noise and pitch."""
    device = rng.device

    def uniform(*shape):
        return torch.rand(size, STEPS, *shape, device=device, generator=rng)

    def integer(limit):
        return torch.randint(limit, (size, STEPS), device=device, generator=rng)

    # At most five moves of two columns. No boundary tells the model to turn.
    delta = integer(5) - 2
    delta[:, 0] = 0
    x = 12 + integer(8)[:, :1] + delta.cumsum(dim=1)
    y = 2 + integer(HEIGHT - 4)
    rows = torch.arange(HEIGHT, device=device)[None, None, :, None]
    cols = torch.arange(WIDTH, device=device)[None, None, None, :]

    def square(cx, cy):
        return ((rows - cy[..., None, None]).abs() <= 1) & ((cols - cx[..., None, None]).abs() <= 1)

    marker = square(x, y)
    distractor = square(integer(WIDTH), integer(HEIGHT))
    background = uniform(HEIGHT, WIDTH) * (0.14 if shifted else 0.07)
    screen = torch.where(marker, 0.83 + uniform(1, 1) * 0.17, background + distractor * 0.32)
    screen = (screen * 255).round() / 255

    # A tone sets a persistent command. Silence means retain it, including STOP.
    cue = integer(6).sub(2).clamp_min(0)
    tone = torch.tensor(HZ, device=device)[cue]
    frequency = tone + (uniform() - 0.5) * (60 if shifted else 24)
    time = torch.arange(SAMPLES, device=device) / RATE
    phase = uniform(1)
    wave = torch.sin(2 * torch.pi * (frequency[..., None] * time + phase))
    if noise_width is None:
        noise_width = 0.08 if shifted else 0.03
    noise = (uniform(SAMPLES) - 0.5) * noise_width
    sound = wave * (cue != SILENCE)[..., None] * (0.18 + 0.52 * uniform(1)) + noise
    sound = (sound * 32767).round() / 32767
    return Episode(screen, sound, cue, targets(x, cue))


def spectrum(sound: Tensor) -> Tensor:
    return torch.fft.rfft(sound, dim=-1).abs() * (2 / SAMPLES)


def reference(screen: Tensor, sound: Tensor) -> Tensor:
    """Task-specific control. Decode commands and measure the bright marker."""
    peak, index = spectrum(sound)[..., 1:].max(-1)
    cue = ((index + 1) / 10).round().long().clamp(1, 3)
    cue.masked_fill_(peak < 0.08, SILENCE)
    bright = (screen > 0.7).sum(-2).float()
    columns = torch.arange(WIDTH, device=screen.device)
    x = (bright * columns).sum(-1) / bright.sum(-1).clamp_min(1)
    return targets(x, cue)


class Policy(nn.Module):
    """A learned visual position, recurrent cue memory and causal action head."""

    def __init__(self, hidden: int):
        super().__init__()
        self.visual = nn.Sequential(nn.Conv2d(1, 8, 3, padding=1), nn.SiLU(), nn.Conv2d(8, 1, 1))
        self.acoustic = nn.Sequential(nn.Linear(SAMPLES // 2 + 1, hidden), nn.SiLU())
        self.memory = nn.GRU(hidden, hidden, batch_first=True)
        self.head = nn.Sequential(nn.Linear(hidden + 1, hidden), nn.SiLU(), nn.Linear(hidden, 3))
        self.register_buffer("columns", torch.arange(WIDTH).float())

    @torch.no_grad()
    def start_bright(self):
        """Initialize one learnable path to attend to light on dark surfaces."""
        first, _, last = self.visual
        first.weight[0].zero_()
        first.weight[0, 0, 1, 1] = 3.0
        first.bias[0] = 0.0
        last.weight[0, 0, 0, 0] = 1.0

    def forward(self, screen: Tensor, sound: Tensor) -> Tensor:
        batch, steps = sound.shape[:2]
        logits = self.visual(screen.reshape(-1, 1, HEIGHT, WIDTH)).flatten(1)
        attention = torch.softmax(logits * 4.0, dim=-1).reshape(batch, steps, HEIGHT, WIDTH)
        x = (attention.sum(-2) * self.columns).sum(-1)
        velocity = torch.diff(x, dim=1, prepend=x[:, :1])
        state, _ = self.memory(self.acoustic(torch.log1p(32 * spectrum(sound))))
        return self.head(torch.cat([velocity[..., None], state], dim=-1))
