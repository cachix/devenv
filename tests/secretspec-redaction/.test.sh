#!/usr/bin/env bash
set -eu

export DEVENV_NO_AI_AGENT=1

devenv-run-tests pty redaction.typescript "devenv shell" >/dev/null <<'SCRIPT'
expect:REDACTION_SHELL_READY
send:./print-secrets.sh\n
expect:TOKEN=[REDACTED]
expect:FILE=[REDACTED]
expect:SPLIT=[REDACTED]
expect:MODE=[REDACTED]
expect:OSC=[REDACTED]
expect:DCS=[REDACTED]
expect:DCS-CANCELLED=[REDACTED]
expect:REDACTION_DONE
send:exit\n
SCRIPT

if grep -aFq 'fixture-shell-token' redaction.typescript ||
   grep -aFq 'fixture-file-contents' redaction.typescript; then
  echo "SecretSpec values reached the terminal transcript" >&2
  exit 1
fi

# Bash's bracketed-paste mode must remain an actual control sequence even
# though its numeric parameter is also one of the secret values.
if ! grep -aFq $'\033[?2004h' redaction.typescript; then
  echo "SecretSpec redaction corrupted the bracketed-paste control" >&2
  exit 1
fi

if ! grep -aFq $'\033P$qm\033\\' redaction.typescript; then
  echo "SecretSpec redaction dropped a valid terminal status query" >&2
  exit 1
fi

if grep -aFq $'\033P$qm\030' redaction.typescript; then
  echo "A cancelled terminal status query was forwarded to the host" >&2
  exit 1
fi

for control in $'\033P+q544e\033\\' $'\033]10;rgb:12/34/56\007' $'\033]52;c;dGVzdA==\007'; do
  if ! grep -aFq "$control" redaction.typescript; then
    echo "SecretSpec redaction changed a valid terminal payload" >&2
    exit 1
  fi
done

encoded_marker=$(printf '[REDACTED]' | base64 | tr -d '\n')
if ! grep -aFq "$(printf '\033]52;c;%s\007' "$encoded_marker")" redaction.typescript; then
  echo "SecretSpec did not redact the decoded clipboard contents" >&2
  exit 1
fi
