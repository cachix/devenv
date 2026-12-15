{ ... }:
{
  processes.worker = {
    # Release the first attempt only after the test starts. The retry can
    # either fail again, remain unready or recover.
    exec = ''
      if [ -f release-worker ]; then
        case "$(cat outcome)" in
          gave_up) exit 23 ;;
          ready) touch worker-ready ;;
        esac
        touch retried
        exec sleep 120
      fi
      touch worker-ready
      while [ ! -f release-worker ]; do sleep 0.05; done
      rm -f worker-ready
      if [ "$(cat outcome)" = exited ]; then exit 0; fi
      exit 23
    '';
    ready.exec = "test -f worker-ready";
    restart.max = 1;
  };
}
