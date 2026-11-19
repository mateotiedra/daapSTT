# ElevenLabs speech-to-text models

Checked 2026-11-19. **For live dictation, try `scribe_v3_live` in place of `scribe_v2_realtime`: same WebSocket and base price, with better accuracy in ElevenLabs’ tests.** For recorded audio, `scribe_v3` is the equivalent upgrade from `scribe_v2`. No cheaper model for either mode appears in the [official API catalog](https://elevenlabs.io/docs/overview/models#models-overview) and [price table](https://elevenlabs.io/pricing/api?price.section=speech_to_text#pricing-table).

## Models and compatibility

| Model ID | API | Status and trade-offs |
| --- | --- | --- |
| `scribe_v1` | Batch | [Original Scribe](https://elevenlabs.io/blog/meet-scribe) (February 2025) already offered word timestamps, speaker diarization and audio-event tags. ElevenLabs [announced removal for July 9, 2026](https://elevenlabs.io/docs/changelog/2026/6/8); not a fallback. |
| `scribe_v2` → `scribe_v3` | [Multipart `POST /v1/speech-to-text`](https://elevenlabs.io/docs/api-reference/speech-to-text/convert) | [v2 launched January 2026](https://elevenlabs.io/blog/introducing-scribe-v2) and remains available. [v3](https://elevenlabs.io/docs/overview/models#scribe-v3) keeps the v2 request parameters, diarization, timestamps, audio-event tags and keyterms; adds number formatting and secondary-language hints. ElevenLabs reports 27% fewer word errors on FLEURS across 102 languages. |
| `scribe_v2_realtime` → `scribe_v3_live` | [WebSocket `/v1/speech-to-text/realtime`](https://elevenlabs.io/docs/api-reference/speech-to-text/v-1-speech-to-text-realtime) | [v2 Realtime launched November 2025](https://elevenlabs.io/blog/introducing-scribe-v2-realtime) and remains available. [v3 Live](https://elevenlabs.io/docs/overview/models#scribe-v3-live) keeps PCM audio, partial/final transcript events, manual/VAD commits and standard keyterms; adds turn prediction, multilingual mode, realtime diarization and a 10,000-term library. The [launch benchmark](https://elevenlabs.io/blog/scribe-v3#multilingual-accuracy-in-realtime) reports 43% lower semantic word error rate and 31% lower word error rate across 102 languages. These are provider benchmarks, not measurements of daapSTT dictation. |

ElevenLabs [listed both v3 models on November 9](https://elevenlabs.io/docs/changelog/2026/11/9) and [announced them on November 10](https://elevenlabs.io/blog/scribe-v3). [`scribe_v2_medical`](https://elevenlabs.io/docs/overview/models#scribe-v2-medical) is a clinical fine-tune on the same batch API at the same price. The newer [Scribe v3 Live Medical](https://elevenlabs.io/docs/overview/models#scribe-v3-live-medical), [announced November 17](https://elevenlabs.io/blog/scribe-v3-live-medical), is early access in ElevenAgents only. [Eleven Realtime Mini/Max](https://elevenlabs.io/docs/overview/models#eleven-realtime) are voice-agent models, not substitutes on the transcription WebSocket.

## Public API pricing (USD)

The [November 17 price cut](https://elevenlabs.io/docs/changelog/2026/11/17) set **$0.20 per audio hour for batch** and **$0.22 per audio hour for realtime** across all self-serve and Business plans, regardless of Scribe version. Enterprise terms are custom and unchanged. The [API plan table](https://elevenlabs.io/pricing/api?price.section=speech_to_text#pricing-table) lists these allowances at base rates (regular monthly prices, before tax):

| Plan | Monthly price | Batch hours included | Realtime hours included |
| --- | ---: | ---: | ---: |
| Free / Pay as you go | No subscription | 4 h 30 min | 2 h 30 min |
| Starter | $6 | 30 | 27 |
| Creator | $22 | 110 | 100 |
| Pro | $99 | 495 | 450 |
| Scale | $299 | 1,495 | 1,359 |
| Business | $990 | 4,950 | 4,500 |

- **Metering:** ElevenLabs counts [each second of audio sent, including silence](https://elevenlabs.io/docs/overview/capabilities/speech-to-text#how-does-billing-work-for-the-speech-to-text-api). The batch API accepts audio ≥100 ms and [bills each independent channel at its full duration](https://elevenlabs.io/docs/api-reference/speech-to-text/convert). The upload minimum is not a published general billing minimum.
- **Keyterms:** The [price table](https://elevenlabs.io/pricing/api?price.section=speech_to_text#pricing-table) lists +$0.08/h realtime; the [keyterm guide](https://elevenlabs.io/docs/eleven-api/guides/how-to/speech-to-text/batch/keyterm-prompting#keyterm-library) says v3 Live’s standard hints and library are charged once even if used together. For batch, the price table lists +$0.05/h, but the [batch API reference](https://elevenlabs.io/docs/api-reference/speech-to-text/convert) says +20% and a 20-second minimum per request if more than 100 keyterms are sent.
- **Other options:** The same price table lists transcript edits at +$0.07/h batch and +$0.12/h realtime. The [batch](https://elevenlabs.io/docs/eleven-api/guides/how-to/speech-to-text/batch/transcript-editing) and [realtime](https://elevenlabs.io/docs/eleven-api/guides/how-to/speech-to-text/realtime/transcript-editing) guides instead say +30%, with a 10-second minimum per batch request or per realtime committed segment respectively. Edits are returned separately and cannot be combined with entity detection/redaction. Batch speaker-role detection requires diarization, excludes multichannel mode and has a documented +10% surcharge. Confirm the conflicting add-on rates against account billing before budgeting.

## What daapSTT would change

- [Realtime](../src/realtime.rs#L169-L189): swap only `model_id` first; keep `pcm_16000`, manual/VAD commits, `no_verbatim=true` and the same keyterms. Turn prediction deliberately changes when segments commit, so do not enable it as part of the model swap. If reducing spend matters, compare recognition with and without paid keyterms before removing useful hints. Batch is $0.02/h cheaper at base rates but gives up live partial transcripts.
- [Batch](../src/transcribe.rs#L119-L166): swap the multipart `model_id`; keep the WAV upload, repeated `keyterms` and top-level `text` response. ElevenLabs [explicitly documents both upgrades as model-ID changes](https://elevenlabs.io/docs/overview/models#scribe-v3).

Compatibility is based on public schemas and current source, not a live transcription. No account pricing, paid requests, or code/configuration changes were made.
