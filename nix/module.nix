{
  config,
  lib,
  pkgs,
  options,
  ...
}:

let
  cfg = if config.services.revue.enable then config.services.revue else config.services.nix-revue;
  enabled = config.services.revue.enable || config.services.nix-revue.enable;

  settingsFormat = pkgs.formats.yaml { };
  configPath =
    if cfg.settings != null then settingsFormat.generate "revue.yaml" cfg.settings else cfg.configFile;

  userHome =
    if cfg.user != null && lib.hasAttr cfg.user config.users.users then
      config.users.users.${cfg.user}.home
    else
      "/home/${cfg.user}";

  userGroup =
    if cfg.group != null then
      cfg.group
    else if cfg.user != null && lib.hasAttr cfg.user config.users.users then
      config.users.users.${cfg.user}.group
    else
      "users";

  revueModuleOptions = {
    enable = lib.mkEnableOption "revue AI PR code review daemon";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.revue;
      defaultText = lib.literalExpression "pkgs.revue";
      description = "The revue package to run.";
    };

    user = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "alice";
      description = "User to run the daemon as when user-level CLI credentials are required. If null, runs with DynamicUser.";
    };

    group = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "users";
      description = "Group to run the daemon as when user is set.";
    };

    listen = lib.mkOption {
      type = lib.types.str;
      default = "127.0.0.1:8383";
      example = "0.0.0.0:8383";
      description = "Address and port for the HTTP dashboard and webhook listener.";
    };

    configFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      example = "/etc/revue/config.yaml";
      description = "Path to the .revue.yaml configuration file. If null and `settings` is unset, the daemon uses its built-in defaults.";
    };

    settings = lib.mkOption {
      type = lib.types.nullOr settingsFormat.type;
      default = null;
      example = lib.literalExpression ''
        {
          providers.cascade = [ "claude" "ollama" ];
          review = {
            min_severity = "error";
            skills = [
              {
                name = "nix-style";
                paths = [ "**/*.nix" ];
              }
            ];
          };
        }
      '';
      description = "Daemon configuration with the keys of `.revue.yaml`, written to the Nix store. The store is world-readable: keep tokens and secrets in `environmentFile`. Cannot be combined with `configFile`.";
    };

    extraPackages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ ];
      example = lib.literalExpression "[ pkgs.semgrep ]";
      description = "Extra packages on the daemon's PATH, such as semgrep for the Pass 0 scan or a provider CLI.";
    };

    environmentFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      example = "/run/secrets/revue.env";
      description = "EnvironmentFile containing runtime secrets (FORGEJO_TOKEN, GITHUB_TOKEN, GEMINI_API_KEY, REVUE_WEBHOOK_SECRET, REVUE_API_KEY).";
    };

    databaseUrl = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "sqlite:///home/alice/.local/share/revue/revue.db?mode=rwc";
      description = "Optional SQLite or PostgreSQL connection string passed via DATABASE_URL. When `user` is set, place SQLite files under `<userHome>/.local/share/revue`; in DynamicUser mode (`user = null`), `/var/lib/revue` is writable.";
    };

    workspaceRoot = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      example = "/srv/repos";
      description = "Optional root directory containing local repository checkouts for tree-context inspection (REVUE_WORKSPACE_ROOT).";
    };

    skillsDir = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      example = "/etc/revue/skills";
      description = "Optional directory of domain SKILL.md review guides (REVUE_SKILLS_DIR).";
    };

    claudeModel = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "opus";
      description = "Model for the Claude CLI provider (REVUE_CLAUDE_MODEL); null follows the subscription's default.";
    };

    persistencePath = lib.mkOption {
      type = lib.types.str;
      default = "/nix/persist";
      example = "/persist";
      description = "Root path for impermanence persistent storage when enabled on the host. The module automatically registers `/var/lib/private/revue` (DynamicUser mode) or `<userHome>/.local/share/revue` (named-user mode when `/home` is not a dedicated persistent mount); hosts should not add duplicate impermanence entries for those paths.";
    };
  };

  extraEnv =
    lib.optionalAttrs (cfg.databaseUrl != null) { DATABASE_URL = cfg.databaseUrl; }
    // lib.optionalAttrs (cfg.workspaceRoot != null) {
      REVUE_WORKSPACE_ROOT = toString cfg.workspaceRoot;
    }
    // lib.optionalAttrs (cfg.skillsDir != null) { REVUE_SKILLS_DIR = toString cfg.skillsDir; }
    // lib.optionalAttrs (cfg.claudeModel != null) { REVUE_CLAUDE_MODEL = cfg.claudeModel; };
in
{
  options.services.revue = revueModuleOptions;
  options.services.nix-revue = revueModuleOptions;

  config = lib.mkIf enabled (
    lib.mkMerge [
      {
        assertions = [
          {
            assertion = !(config.services.revue.enable && config.services.nix-revue.enable);
            message = "Cannot enable both services.revue and services.nix-revue.";
          }
          {
            assertion = cfg.settings == null || cfg.configFile == null;
            message = "services.revue: set either settings or configFile, not both.";
          }
        ];

        systemd.tmpfiles.settings."10-revue" =
          lib.optionalAttrs (cfg.user != null) {
            "${userHome}/.local/share/revue".d = {
              inherit (cfg) user;
              group = userGroup;
              mode = "0750";
            };
          }
          // lib.optionalAttrs (cfg.user == null && options.environment ? persistence) {
            "/var/lib/private".d = {
              user = "root";
              group = "root";
              mode = "0700";
            };
            "${cfg.persistencePath}/var/lib/private".d = {
              user = "root";
              group = "root";
              mode = "0700";
            };
          };

        systemd.services.revue = {
          description = "revue AI PR code review webhook daemon";
          after = [ "network.target" ];
          wantedBy = [ "multi-user.target" ];

          path = [
            pkgs.git
            pkgs.jujutsu
            pkgs.bash
            pkgs.openssl
          ]
          ++ cfg.extraPackages
          ++ lib.optionals (cfg.user != null) [
            "/etc/profiles/per-user/${cfg.user}"
            "/run/current-system/sw"
          ];

          environment =
            (
              if cfg.user != null then
                {
                  HOME = userHome;
                  REVUE_DATA_DIR = "${userHome}/.local/share/revue";
                }
              else
                {
                  REVUE_DATA_DIR = "/var/lib/revue";
                }
            )
            // extraEnv;

          serviceConfig = {
            ExecStart = lib.escapeShellArgs (
              [ (lib.getExe cfg.package) ]
              ++ lib.optionals (configPath != null) [
                "--config"
                (toString configPath)
              ]
              ++ [
                "daemon"
                "--listen"
                cfg.listen
              ]
            );
            EnvironmentFile = lib.mkIf (cfg.environmentFile != null) cfg.environmentFile;
            Restart = "always";
            RestartSec = "5s";
          }
          // (
            if cfg.user != null then
              {
                User = cfg.user;
                Group = userGroup;
                DynamicUser = false;
                ProtectSystem = "strict";
                ProtectHome = "read-only";
                ReadWritePaths = [
                  "-${userHome}/.gemini"
                  "${userHome}/.local/share/revue"
                ];
                NoNewPrivileges = true;
                PrivateTmp = true;
              }
            else
              {
                DynamicUser = true;
                StateDirectory = "revue";
                ProtectSystem = "strict";
                ProtectHome = true;
                NoNewPrivileges = true;
                PrivateTmp = true;
              }
          );
        };
      }
      # Persist state on impermanence hosts unless userHome sits on a dedicated persistent /home mount.
      (lib.optionalAttrs (options.environment ? persistence) (
        let
          homeIsPersistentFs =
            (userHome == "/home" || lib.hasPrefix "/home/" userHome)
            && (config.fileSystems ? "/home")
            && (config.fileSystems."/home".fsType or "") != "tmpfs";
        in
        {
          environment.persistence."${cfg.persistencePath}".directories =
            if cfg.user == null then
              [ "/var/lib/private/revue" ]
            else
              lib.optionals (!homeIsPersistentFs) [
                {
                  directory = "${userHome}/.local/share/revue";
                  inherit (cfg) user;
                  group = userGroup;
                  mode = "0750";
                }
              ];
        }
      ))
    ]
  );
}
