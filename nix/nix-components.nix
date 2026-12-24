# The Nix fork omits hashes and revisions for live local inputs. Allow
# fetchTree to read their metadata when local paths are explicitly enabled.
{ nix, pkgs }:
(nix.lib.makeComponents { inherit pkgs; }).overrideScope (
  _final: prev: {
    nix-expr = prev.nix-expr.overrideAttrs (old: {
      patches = (old.patches or [ ]) ++ [ ./nix-expr-local-inputs.patch ];
    });
  }
)
