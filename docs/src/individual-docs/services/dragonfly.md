Since devenv 2.4.1, `services.dragonfly` runs [Dragonfly](https://www.dragonflydb.io/), an in-memory data store compatible with the Redis and Memcached APIs.

By default Dragonfly only listens on a unix socket, found at `$DRAGONFLY_UNIX_SOCKET`.
With `pkgs.redis` in `packages`:

```console
$ redis-cli -s "$DRAGONFLY_UNIX_SOCKET" ping
PONG
```

Set `port` to listen on TCP instead. The allocated port is in `$DRAGONFLY_PORT`.

Its nixpkgs package, `pkgs.dragonflydb`, is unfree and Linux-only, so allow unfree packages in `devenv.yaml`:

```yaml
allow_unfree: true
```

[comment]: # (Please add your documentation above this line)

@AUTOGEN_OPTIONS@
