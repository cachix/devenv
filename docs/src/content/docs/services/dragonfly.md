---
title: "dragonfly"
---

<!-- Do not edit this generated file. Edit docs/src/individual-docs instead. -->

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

## Options

### services.dragonfly.enable



Whether to enable Dragonfly process.



*Type:*
boolean



*Default:*

```nix
false
```



*Example:*

```nix
true
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/services/dragonfly.nix](https://github.com/cachix/devenv/blob/main/src/modules/services/dragonfly.nix)



### services.dragonfly.package



Which package of Dragonfly to use



*Type:*
package



*Default:*

```nix
pkgs.dragonflydb
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/services/dragonfly.nix](https://github.com/cachix/devenv/blob/main/src/modules/services/dragonfly.nix)



### services.dragonfly.bind

The IP interface to bind to.
` null ` means “all interfaces”.



*Type:*
null or string



*Default:*

```nix
"127.0.0.1"
```



*Example:*

```nix
"127.0.0.1"
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/services/dragonfly.nix](https://github.com/cachix/devenv/blob/main/src/modules/services/dragonfly.nix)



### services.dragonfly.extraArgs



Additional arguments passed to ` dragonfly `.
See [https://www.dragonflydb.io/docs/managing-dragonfly/flags](https://www.dragonflydb.io/docs/managing-dragonfly/flags).



*Type:*
list of string



*Default:*

```nix
[ ]
```



*Example:*

```nix
[
  "--maxmemory=1gb"
]
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/services/dragonfly.nix](https://github.com/cachix/devenv/blob/main/src/modules/services/dragonfly.nix)



### services.dragonfly.port



The TCP port to accept connections.
With the default, 0, Dragonfly does not listen on TCP and a unix socket file will be found at $DRAGONFLY_UNIX_SOCKET.



*Type:*
16 bit unsigned integer; between 0 and 65535 (both inclusive)



*Default:*

```nix
0
```



*Example:*

```nix
6379
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/services/dragonfly.nix](https://github.com/cachix/devenv/blob/main/src/modules/services/dragonfly.nix)
