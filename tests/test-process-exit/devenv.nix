{ ... }:
{
  processes.worker = {
    # Release the first attempt only after the test starts. The retry can
    # either fail again, remain unready or recover.
    exec = ''
      if [ -f worker-started ]; then
        case "$(cat outcome)" in
          gave_up) exit 23 ;;
          crash-loop) touch retried; sleep 0.25; exit 23 ;;
          ready) touch worker-ready ;;
        esac
        touch retried
        exec sleep 120
      fi
      touch worker-started worker-ready
      while [ ! -f release-worker ]; do sleep 0.05; done
      rm -f worker-ready
      if [ "$(cat outcome)" = exited ]; then exit 0; fi
      exit 23
    '';
    ready =
      if
        builtins.pathExists ./outcome
        && builtins.elem (builtins.readFile ./outcome) [
          "no-probe\n"
          "crash-loop\n"
        ]
      then
        null
      else
        { exec = "test -f worker-ready"; };
    restart.max = 1;
  };
}
