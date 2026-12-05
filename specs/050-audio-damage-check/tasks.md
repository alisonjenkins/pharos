# Tasks: Find damage in the sound of music and audiobooks (050)

- [x] T1 `pharos_transcode::sound_check`: streaming gap and click analyser over two-channel float PCM, fixed memory; `check_sound` spawns ffmpeg (one thread, nice 19) and reads its WAV pipe on a nice-19 thread (FR-001, FR-002, FR-006, FR-007, V1558).
- [x] T2 Synthetic clean corpus in tests: busy music, decaying stop, long pause, speech with pauses, drums, clipping; a dropout found through an MP3 encode (FR-003, V1558).
- [x] T3 `IntegrityReport.sound`, `attach_sound`, `damaged_sound` label; sound damage does not break playback (FR-004, V1556).
- [x] T4 Sweep: listen after a clean container verdict; a verdict without a current sound check is listened to without a second demux; videos and books never (FR-005, V1557).
- [x] T5 Signals `pharos_sound_check_total{outcome}`, `pharos_sound_check_findings_total{shape}`, `pharos_sound_check_seconds`, logs on every outcome; counter test verified red when disarmed (FR-008).
- [x] T6 Admin Damaged files: verdict words, counts ("Heard 2 gaps, 1 click"); title page and player line for damaged sound (FR-004, FR-009).
- [x] T7 Tuned on the deployment's library with `examples/sound_check`: the reported song found, 244 other files clean (SC-001, SC-002).
- [x] T8 After deploy: `sum by (outcome) (increase(pharos_sound_check_total[1d]))` and the `sound check: damaged sound` log lines (`{namespace="pharos"} |= "sound check: damaged sound"`) reviewed against a listen of the first few listed (SC-001, SC-003).
- [x] T8 result: the reported song is listed (both gaps and the click, positions as tuned); 52 audiobook chapters and three songs were also listed for clicks, all onsets (B1553).
- [x] T9 Click rule needs settled sound and a bar of 8 000; `SOUND_CHECK_VERSION` 2 (B1553, V1563).
- [ ] T10 After deploy: the measured onsets drop off the list and the reported song stays listed.
