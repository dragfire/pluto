# Prompt Steering

## Status

Implemented on the `feat/steer` branch.

## Decisions

- Busy prompt submission steers the current prompt turn; Pluto does not queue a
  fresh follow-up prompt turn.
- Steers wait through the current model request and its tool batch, then enter
  the next request as separate ordered user messages.
- The volatile queue is limited to eight messages and 32 KiB total UTF-8 text.
- Engine acknowledgements, not channel delivery, determine whether a steer was
  queued, applied, or rejected.
- Undelivered text returns to the composer on cancellation or terminal failure
  and is not restored after process restart.
