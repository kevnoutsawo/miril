# Miril roadmap

The Linux CPU developer preview serves Whisper and Parakeet through one shared
runner supervisor. The desktop client still uses Whisper directly.

## Next milestones

1. Benchmark Vulkan and extend shared runner support to chat and ONNX models.
2. Add streamed speech synthesis, common audio formats, authenticated server
   access and portable binaries for the public alpha.
3. Move desktop dictation onto the engine. Improve cancellation, paste recovery,
   dictionary shortcuts and local usage statistics. Keep telemetry opt-in.
4. Expand voice tools and hosted metering.

## Known gaps

The preview accepts WAV uploads. Keep the unauthenticated API on loopback.
Desktop dictation currently supports push-to-talk. Windows and macOS still
need runtime testing.
