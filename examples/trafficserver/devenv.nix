{ config, pkgs, ... }:

let
  port = config.processes.trafficserver.ports.http.value;
in
{
  packages = [
    pkgs.curl
    pkgs.jq
  ];

  services.trafficserver = {
    enable = true;
    remap = "map / http://127.0.0.1 @plugin=generator.so";
    records.proxy.config = {
      proxy_name = "devenv.test";
      http.server_ports = "${toString port}:ipv4";

      diags.logfile.filename = "stdout";
      error.logfile.filename = "stderr";

      admin.user_id = "#-1";
    };
  };

  processes.trafficserver.ports.http.allocate = 18080;
  env.TRAFFICSERVER_PORT = port;
}
