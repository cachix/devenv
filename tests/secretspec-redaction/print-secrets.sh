#!/usr/bin/env bash
set -eu

printf 'TOKEN=%s\n' "$TEST_TOKEN"
printf 'FILE='
cat "$TEST_FILE"
printf '\n'
# Separate writes exercise the streaming state across PTY reads.
printf 'SPLIT='
printf '%s' "$TEST_TOKEN" | dd bs=1 count=8 2>/dev/null
sleep 0.1
printf '%s\n' "$TEST_TOKEN" | dd bs=1 skip=8 2>/dev/null
# These controls must survive even when numeric values are secret patterns.
printf '\033[?2004h\033[0mMODE=2004\n'
printf '\033]0;%s\007' "$TEST_TOKEN"
# Interrupted OSC/DCS controls must resume masking ordinary terminal text.
printf '\033]10;?\033[0mOSC=%s\n' "$TEST_TOKEN"
printf '\033P$qm\033[0mDCS=%s\n' "$TEST_TOKEN"
# A valid status query still reaches the host, while malformed and cancelled
# requests must never be forwarded.
printf '\033P$qm\033\\'
printf '\033P$q%s\033\\' "$TEST_TOKEN"
printf '\033P$qm\030DCS-CANCELLED=%s\033\\\n' "$TEST_TOKEN"
# Preserve valid capability and color parameters and match clipboard text
# before encoding. The clipboard word "test" has a matching wire encoding.
printf '\033P+q544e\033\\'
printf '\033]10;rgb:12/34/56\007'
printf '\033]10;%s\007' "$TEST_TOKEN"
printf '\033]52;c;dGVzdA==\007'
printf '\033]52;c;%s\007' "$(printf '%s' "$TEST_TOKEN" | base64 | tr -d '\n')"
printf 'REDACTION_DONE\n'
