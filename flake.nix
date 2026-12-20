{
  description = "Self-hosted, forge-agnostic AI code review engine";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      nixFiles = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions [
          ./flake.nix
          ./nix
        ];
      };
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          revue = pkgs.callPackage ./nix/package.nix { };
        in
        {
          default = revue;
          inherit revue;
          inherit (revue.passthru) web;
        }
      );

      checks = forAllSystems (
        pkgs:
        let
          inherit (self.packages.${pkgs.stdenv.hostPlatform.system}) revue web;
        in
        {
          inherit revue web;
          inherit (revue.passthru.tests) daemon-smoke;
          nix-lint =
            pkgs.runCommand "revue-nix-lint"
              {
                nativeBuildInputs = [
                  pkgs.nixfmt
                  pkgs.statix
                  pkgs.deadnix
                ];
              }
              ''
                cd ${nixFiles}
                nixfmt --check flake.nix nix/package.nix nix/module.nix
                statix check .
                deadnix --fail .
                touch "$out"
              '';
        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # The module renders `settings` to a file the daemon is started with.
          module-settings =
            let
              machine = lib.nixosSystem {
                inherit (pkgs.stdenv.hostPlatform) system;
                modules = [
                  self.nixosModules.default
                  {
                    system.stateVersion = lib.trivial.release;
                    services.revue = {
                      enable = true;
                      # Any program will do: the unit is only rendered, and this keeps revue out of the closure.
                      package = pkgs.hello;
                      extraPackages = [ pkgs.jq ];
                      settings = {
                        providers.cascade = [ "claude" ];
                        review.skills = [
                          {
                            name = "nix-style";
                            paths = [ "**/*.nix" ];
                          }
                        ];
                      };
                    };
                  }
                ];
              };
              unit = machine.config.systemd.services.revue;
            in
            pkgs.runCommand "revue-module-settings"
              {
                execStart = unit.serviceConfig.ExecStart;
                unitPath = lib.makeBinPath (lib.filter lib.isDerivation unit.path);
              }
              ''
                config="$(grep -o '/nix/store/[^ ]*-revue\.yaml' <<<"$execStart")"
                grep -q 'cascade' "$config"
                grep -q 'nix-style' "$config"
                grep -q -- "--config $config daemon" <<<"$execStart"
                grep -q '${lib.getBin pkgs.jq}/bin' <<<"$unitPath"
                touch "$out"
              '';
        }
      );

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.rustfmt
            pkgs.rust-analyzer
            pkgs.pkg-config
            pkgs.sqlite
            pkgs.git
            pkgs.nodejs
            pkgs.just
            pkgs.nixfmt
            pkgs.statix
            pkgs.deadnix
          ];
          env = {
            LIBSQLITE3_SYS_USE_PKG_CONFIG = "1";
          };
        };
      });

      overlays.default = final: _prev: {
        revue = self.packages.${final.stdenv.hostPlatform.system}.default;
        nix-revue = self.packages.${final.stdenv.hostPlatform.system}.default;
      };

      nixosModules = {
        default = {
          imports = [ ./nix/module.nix ];
          nixpkgs.overlays = [ self.overlays.default ];
        };
        revue = self.nixosModules.default;
        nix-revue = self.nixosModules.default;
      };
    };
}
