{ config, ... }:
let
  procs = config.process.managers.mprocs.settings.procs;
in
{
  process.manager.implementation = "mprocs";
  processes.web.exec = "sleep infinity";
  processes.worker = {
    exec = "echo manual";
    env.FOO = "bar";
    start.enable = false;
  };

  assertions = [
    {
      assertion = procs.worker.cmd == [ "bash" "-c" "echo manual" ] && !procs.worker.autostart;
      message = "A disabled process should be available for manual start in mprocs.";
    }
    {
      assertion = procs.worker.env.FOO == "bar";
      message = "A manually started process should keep its environment in mprocs.";
    }
    {
      assertion =
        procs.web.cmd == [ "bash" "-c" config.process.taskCommands.web ]
        && (procs.web.autostart or true);
      message = "A regular process should start automatically through devenv-tasks.";
    }
  ];
}
