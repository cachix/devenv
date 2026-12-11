{ config, ... }:
{
  env.POSTGRES_READY_PROBE = config.processes.postgres.ready.exec;

  services.postgres = {
    enable = true;
    listen_addresses = "localhost";
    port = 2345;
    initialScript = ''
      CREATE USER postgres SUPERUSER;
    '';
  };
}
