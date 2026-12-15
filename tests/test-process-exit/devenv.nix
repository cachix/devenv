{ ... }:
{
  processes.worker = {
    # Wait until the test script is running, so startup itself succeeds.
    exec = ''
      while [ ! -f release-worker ]; do sleep 0.05; done
      exit "$(cat worker-exit)"
    '';
    restart.max = 1;
  };
}
