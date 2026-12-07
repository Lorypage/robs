# Audio Engine & DSP Design (`robs-audio`)

`robs-audio` is a pure-Rust, clean-room multi-track audio engine modeled on OBS Studio's audio pipeline.

## Signal Flow

```mermaid
flowchart LR
    In["Source AudioFrame (any rate/layout)"] --> R["AudioResampler (Catmull-Rom + Remix)"]
    R --> B["Sine-Law Stereo Balance"]
    B --> M["Optional Force Mono"]
    M --> F["AudioFilterChain (9 Built-In DSP Filters)"]
    F --> V["Volmeter (Sample / 5x True-Peak + RMS)"]
    F --> Ring["PlanarRingBuffer (70ms Drift Snap, Sync Offset)"]
    F --> Mon["Monitor Ring (MonitorOnly / MonitorAndOutput)"]
    Ring --> Mix["6-Track Mixer (1024-sample quantum, mixers_mask, volume/mute/PTM/PTT)"]
    Mix --> Clamp["Clamp [-1.0, 1.0] & NaN Sanitize"]
```

## Key Invariants
- **Quantum:** 1024 samples per tick (`21.33 ms` at 48 kHz) across up to 6 independent output tracks (`0..6`) and up to 8 channels (`Mono` through `7.1`).
- **Fader Curves:** Exact OBS `Cubic` (`def^3`), `IEC 60-268-18` (7-segment piecewise linear dB), and `Logarithmic` (`-102 * (102/6)^(-def) + 6`).
- **True-Peak Metering:** 5× oversampling using 4-tap Whittaker-Shannon sinc interpolation (`t = -0.3, -0.1, +0.1, +0.3`) carrying 4 boundary samples across frames.
- **Built-In Filters:** Gain, Invert Polarity, Compressor (with external sidechain ducking), Limiter, Noise Gate (hysteresis + hold/release), Expander (RMS/Peak), Upward Compressor (soft knee + noise-floor rolloff), 3-Band EQ (4-pole 800 Hz / 5 kHz crossover with 3-sample phase delay compensation), and 8-band Spectral Noise Suppression.
