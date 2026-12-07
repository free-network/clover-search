# NixOS module: the crawler as a long-running service, a timer that builds and publishes,
# a long-running seeder that keeps the published chunks hosted, and (with an environment
# file holding GITHUB_TOKEN) a timer for GitHub source search; optionally a long-running
# renderer that loads every website in headless Chromium (DESIGN.md §13).
# See README.md "Running it" and DESIGN.md §5 "Operations".
self:
{ config, lib, pkgs, ... }:

let
  cfg = config.services.clover-search;
  inherit (lib) mkOption mkEnableOption mkIf types optionalString escapeShellArg;

  crawlUnit = "clover-search-crawl.service";
  group = config.users.users.${cfg.user}.group;

  # Global flags first, then the subcommand and its flags.
  cli = sub: args:
    "${lib.getExe cfg.package} --data-dir ${escapeShellArg cfg.dataDir} ${sub} ${args}";
  nodeFlag = optionalString (cfg.nodeUrl != null) "--node ${escapeShellArg cfg.nodeUrl}";

  common = {
    User = cfg.user;
    Group = group;
    # `.env` in the working directory is read too; real environment variables win.
    WorkingDirectory = cfg.dataDir;
    NoNewPrivileges = true;
    PrivateTmp = true;
    Environment = sentryEnv;
  };
  sentryEnv = lib.optionals (cfg.sentryDsn != null) [
    "SENTRY_DSN=${cfg.sentryDsn}"
    "SENTRY_ENVIRONMENT=production"
    # anyhow errors carry a backtrace only with this; Sentry shows it as the stack.
    "RUST_LIB_BACKTRACE=1"
  ];
in
{
  imports = [
    (lib.mkRemovedOptionModule [ "services" "clover-search" "republishOlderThan" ] ''
      Index v6 keeps published chunks hosted with the clover-search-seed service
      (subscriptions) instead of re-publishing them; see services.clover-search.seed.
    '')
  ];

  options.services.clover-search = {
    enable = mkEnableOption "the clover-search crawler and daily build + publish";

    package = mkOption {
      type = types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "clover-search.packages.\${system}.default";
      description = "The clover-search package.";
    };

    user = mkOption {
      type = types.str;
      default = "clover-search";
      description = ''
        User the services run as. The default user is created as a system user; any
        other user must exist already (e.g. the user whose data dir is reused).
      '';
    };

    dataDir = mkOption {
      type = types.str;
      default = "/var/lib/clover-search";
      description = "`--data-dir`: crawl/, processed/, build/ and build.sqlite. Created if missing.";
    };

    seedsFile = mkOption {
      type = types.path;
      default = ../seeds.toml;
      defaultText = lib.literalExpression "./seeds.toml of this flake";
      description = "Seed list passed to `crawl --seeds`.";
    };

    nodeUrl = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "ws://127.0.0.1:7509/v1/contract/command?encodingProtocol=native";
      description = "WebSocket API of the Freenet node (`--node`); null uses the built-in default (127.0.0.1:7509).";
    };

    signingKeyFile = mkOption {
      type = types.str;
      example = "/etc/clover-search/publisher.key";
      description = ''
        ed25519 key from `clover-search keygen`. An absolute path read by systemd
        (LoadCredential=), so it can stay root-only and never enters the Nix store.
      '';
    };

    publishSchedule = mkOption {
      type = types.str;
      default = "daily";
      description = "systemd OnCalendar= of `build` + `publish`.";
    };

    seed = {
      grace = mkOption {
        type = types.str;
        default = "1d";
        description = ''
          `seed --grace`: chunks of a superseded snapshot stay subscribed this long
          after a newer one is published (DESIGN.md §12).
        '';
      };
      refresh = mkOption {
        type = types.str;
        default = "10m";
        description = "`seed --refresh`: how often the seeder re-reads the published chunks.";
      };
    };

    render = {
      enable = mkEnableOption "the headless Chromium renderer (`clover-search render`, DESIGN.md §13)";
      chromium = mkOption {
        type = types.package;
        default = pkgs.chromium;
        defaultText = lib.literalExpression "pkgs.chromium";
        description = "Chromium used by `render --chrome`.";
      };
      memoryMax = mkOption {
        type = types.str;
        default = "1536M";
        description = "MemoryMax= of the renderer (Chromium included).";
      };
    };

    sentryDsn = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "https://<key>@o<org>.ingest.de.sentry.io/<project>";
      description = ''
        SENTRY_DSN of every service: errors, panics, spans and logs go to Sentry
        (environment `production`). Null sends nothing.
      '';
    };

    environmentFile = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "/etc/clover-search/env";
      description = ''
        EnvironmentFile= of the crawler and of `sources search`, read by systemd (may be
        root-only; an absolute path, never copied to the Nix store): `GITHUB_TOKEN=...`
        for `sources search`, `DEEPSEEK_API_KEY=...` (and optionally `LLM_BASE_URL`,
        `LLM_MODEL`) for the crawler's LLM judgments. When set, `sources search` runs on
        `sourcesSearch.schedule`.
      '';
    };

    admin = {
      enable = mkEnableOption "the reports admin UI and inbox poll (`clover-search admin`, DESIGN.md §14)";
      keyFile = mkOption {
        type = types.str;
        example = "/etc/clover-search/reports.key";
        description = ''
          The reports inbox's secret, from `clover-search keygen`. Read by systemd
          (LoadCredential=), so it stays root-only and never enters the Nix store.
          `clover-search reports-address <key>` prints the address the UI is built with.
        '';
      };
      listen = mkOption {
        type = types.str;
        default = "127.0.0.1:6565";
        description = "Where the admin UI listens. It has no login: keep it local and put Cloudflare Access (or similar) in front.";
      };
    };

    sourcesSearch = {
      schedule = mkOption {
        type = types.str;
        default = "weekly";
        description = "systemd OnCalendar= of `sources search`.";
      };
      limit = mkOption {
        type = types.ints.positive;
        default = 10;
        description = "`sources search --limit`: contracts searched per run.";
      };
    };
  };

  config = mkIf cfg.enable {
    assertions = [{
      assertion = !lib.hasPrefix builtins.storeDir cfg.signingKeyFile
        && (cfg.environmentFile == null || !lib.hasPrefix builtins.storeDir cfg.environmentFile)
        && (!cfg.admin.enable || !lib.hasPrefix builtins.storeDir cfg.admin.keyFile);
      message = "services.clover-search: signingKeyFile, environmentFile and admin.keyFile must not be in the Nix store.";
    }];

    users.users = mkIf (cfg.user == "clover-search") {
      clover-search = {
        isSystemUser = true;
        group = "clover-search";
        home = cfg.dataDir;
      };
    };
    users.groups = mkIf (cfg.user == "clover-search") { clover-search = { }; };

    systemd.tmpfiles.rules = [ "d ${cfg.dataDir} 0750 ${cfg.user} ${group} -" ]
      ++ lib.optional cfg.render.enable "d ${cfg.dataDir}/render-home 0700 ${cfg.user} ${group} -";

    systemd.services.clover-search-crawl = {
      description = "clover-search crawler";
      wantedBy = [ "multi-user.target" ];
      after = [ "network.target" ];
      # A node outage pauses the crawler (it retries on its own); anything fatal restarts it.
      serviceConfig = common // {
        ExecStart = cli "crawl" "--seeds ${cfg.seedsFile} ${nodeFlag}";
        Restart = "on-failure";
        RestartSec = "60s";
      } // lib.optionalAttrs (cfg.environmentFile != null) {
        # DEEPSEEK_API_KEY for the LLM judgments (without it they are off).
        EnvironmentFile = cfg.environmentFile;
      };
    };

    # Reports (DESIGN.md §14): polls the inbox into crawl.sqlite and serves the queue.
    systemd.services.clover-search-admin = mkIf cfg.admin.enable {
      description = "clover-search reports admin";
      wantedBy = [ "multi-user.target" ];
      after = [ "network.target" ];
      serviceConfig = common // {
        LoadCredential = "reports-key:${cfg.admin.keyFile}";
        ExecStart = cli "admin" "--key %d/reports-key --listen ${cfg.admin.listen} ${nodeFlag}";
        Restart = "on-failure";
        RestartSec = "60s";
      } // lib.optionalAttrs (cfg.environmentFile != null) {
        # DEEPSEEK_API_KEY for LLM moderation, once it exists.
        EnvironmentFile = cfg.environmentFile;
      };
    };

    # `build` only reads processed.sqlite (WAL) and the tantivy index, so it runs while
    # the crawler writes; `publish` then reads the build dir.
    # Build once, then publish that build: the crawler keeps changing the data, so a
    # retry that rebuilt would start a new generation (and its uploads) every time.
    systemd.services.clover-search-build = {
      description = "clover-search build";
      after = [ "network.target" ];
      onSuccess = [ "clover-search-publish.service" ];
      serviceConfig = common // {
        Type = "oneshot";
        ExecStart = cli "build" "";
      };
    };
    # A PUT can time out on the live network; publish resumes, so retry a few times.
    systemd.services.clover-search-publish = {
      description = "clover-search publish (of the last build)";
      after = [ "network.target" "clover-search-build.service" ];
      startLimitBurst = 8;
      startLimitIntervalSec = 6 * 3600;
      serviceConfig = common // {
        Type = "oneshot";
        LoadCredential = "signing-key:${cfg.signingKeyFile}";
        ExecStart = cli "publish" "--key %d/signing-key --timeout 240 ${nodeFlag}";
        Restart = "on-failure";
        RestartSec = "5min";
      };
    };

    # Subscriptions last while their connection is open: the seeder runs for good and
    # picks up every newly published snapshot from build.sqlite on its own.
    systemd.services.clover-search-seed = {
      description = "clover-search seeder (keeps the published index hosted)";
      wantedBy = [ "multi-user.target" ];
      after = [ "network.target" ];
      serviceConfig = common // {
        ExecStart = cli "seed"
          "--grace ${escapeShellArg cfg.seed.grace} --refresh ${escapeShellArg cfg.seed.refresh} ${nodeFlag}";
        Restart = "always";
        RestartSec = "60s";
      };
    };

    # Separate from the crawler so a Chromium crash or memory spike never stalls crawling;
    # it only writes renders to crawl.sqlite and the blob store, the crawler merges them.
    systemd.services.clover-search-render = mkIf cfg.render.enable {
      description = "clover-search renderer (websites in headless Chromium)";
      wantedBy = [ "multi-user.target" ];
      after = [ "network.target" crawlUnit ];
      serviceConfig = common // {
        ExecStart = cli "render" "--chrome ${lib.getExe cfg.render.chromium} ${nodeFlag}";
        Restart = "always";
        RestartSec = "60s";
        MemoryMax = cfg.render.memoryMax;
        # Chromium keeps its profile under $HOME.
        Environment = sentryEnv ++ [ "HOME=${cfg.dataDir}/render-home" ];
      };
    };

    systemd.timers.clover-search-build = {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = cfg.publishSchedule;
        Persistent = true;
      };
    };

    # `sources search` needs the tantivy writer, which the crawler holds while it runs
    # (tantivy allows one writer per index): stop the crawler for the search and start it
    # again afterwards, whether the search succeeded or not.
    systemd.services.clover-search-sources = mkIf (cfg.environmentFile != null) {
      description = "clover-search GitHub source search";
      after = [ "network.target" crawlUnit ];
      conflicts = [ crawlUnit ];
      serviceConfig = common // {
        Type = "oneshot";
        EnvironmentFile = cfg.environmentFile;
        ExecStart = cli "sources" "search --limit ${toString cfg.sourcesSearch.limit}";
        # `+`: as root, which may start system units.
        ExecStopPost = "+${config.systemd.package}/bin/systemctl start --no-block ${crawlUnit}";
      };
    };
    systemd.timers.clover-search-sources = mkIf (cfg.environmentFile != null) {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = cfg.sourcesSearch.schedule;
        Persistent = true;
      };
    };
  };
}
