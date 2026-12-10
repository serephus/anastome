{
  config,
  lib,
  pkgs,
  defaultPackage,
  ...
}:

let
  cfg = config.services.anastome;
  stateDir = "/var/lib/anastome";

  credentials = [
    "app.pem:${cfg.privateKeyFile}"
    "webhook.secret:${cfg.webhookSecretFile}"
  ];

  environment =
    [
      "APP_ID=${toString cfg.appId}"
      "APP_SLUG=${cfg.appSlug}"
      "RUST_LOG=${cfg.logLevel}"
      "HOME=${stateDir}"
      "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
      "APP_PRIVATE_KEY_FILE=%d/app.pem"
      "WEBHOOK_SECRET_FILE=%d/webhook.secret"
    ]
    ++ lib.mapAttrsToList (name: value: "${name}=${value}") cfg.environment;
in
{
  options.services.anastome = {
    enable = lib.mkEnableOption "the anastome semi-linear merge queue";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPackage;
      defaultText = lib.literalExpression "anastome.packages.<system>.default";
      description = "anastome package to run (the flake's crate2nix build).";
    };

    appId = lib.mkOption {
      type = lib.types.ints.positive;
      description = "GitHub App id.";
    };

    bind = lib.mkOption {
      type = lib.types.str;
      default = "127.0.0.1:8080";
      description = "HTTP bind address. nginx should proxy to it.";
    };

    appSlug = lib.mkOption {
      type = lib.types.str;
      default = "anastome";
      description = "GitHub App slug, used to ignore the bot's own comments.";
    };

    logLevel = lib.mkOption {
      type = lib.types.str;
      default = "anastome=info";
      description = "RUST_LOG filter.";
    };

    privateKeyFile = lib.mkOption {
      type = lib.types.path;
      description = "PEM private key of the GitHub App.";
    };

    webhookSecretFile = lib.mkOption {
      type = lib.types.path;
      description = "File containing the webhook HMAC secret.";
    };

    environment = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      description = "Extra environment variables.";
    };

    nginx = {
      enable = lib.mkEnableOption "an nginx virtual host for anastome";
      hostName = lib.mkOption {
        type = lib.types.str;
        default = "";
        example = "mq.example.com";
        description = "Public host name for the webhook.";
      };
      enableACME = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Obtain a Let's Encrypt certificate with NixOS ACME.";
      };
    };
  };

  config = lib.mkMerge [
    (lib.mkIf cfg.enable {
      assertions = [
        {
          assertion = !cfg.nginx.enable || cfg.nginx.hostName != "";
          message = "services.anastome.nginx.hostName is required when nginx is enabled";
        }
      ];

      users.groups.anastome = { };
      users.users.anastome = {
        isSystemUser = true;
        group = "anastome";
        home = stateDir;
        description = "anastome merge queue";
      };

      systemd.services.anastome = {
        description = "anastome semi-linear merge queue";
        wantedBy = [ "multi-user.target" ];
        after = [ "network-online.target" ];
        wants = [ "network-online.target" ];

        serviceConfig = {
          ExecStart = lib.escapeShellArgs [
            "${cfg.package}/bin/anastome"
            "--database" "${stateDir}/anastome.redb"
            "--git-root" "${stateDir}/repos"
            "--bind" cfg.bind
          ];
          User = "anastome";
          Group = "anastome";
          StateDirectory = "anastome";
          StateDirectoryMode = "0700";
          WorkingDirectory = stateDir;
          # The process holds the App key and installation tokens in memory.
          LimitCORE = 0;
          Restart = "always";
          RestartSec = 10;
          UMask = "0077";

          LoadCredential = credentials;
          Environment = environment;

          NoNewPrivileges = true;
          PrivateTmp = true;
          ProtectSystem = "strict";
          ProtectHome = true;
          ProtectKernelTunables = true;
          ProtectKernelModules = true;
          ProtectControlGroups = true;
          RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_UNIX" ];
          RestrictNamespaces = true;
          LockPersonality = true;
          SystemCallArchitectures = "native";
          MemoryMax = "512M";
        };

        # git is invoked for mirroring, rebasing, patch-ids, and the audit.
        path = [ pkgs.git ];
      };
    })

    (lib.mkIf (cfg.enable && cfg.nginx.enable) {
      services.nginx.enable = true;
      services.nginx.virtualHosts.${cfg.nginx.hostName} = {
        forceSSL = cfg.nginx.enableACME;
        enableACME = cfg.nginx.enableACME;
        locations."/" = {
          proxyPass = "http://${cfg.bind}";
          extraConfig = ''
            proxy_set_header Host $host;
            proxy_set_header X-Real-IP $remote_addr;
            proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
            proxy_set_header X-Forwarded-Proto $scheme;
          '';
        };
      };
      security.acme.acceptTerms = lib.mkIf cfg.nginx.enableACME true;
    })
  ];
}
