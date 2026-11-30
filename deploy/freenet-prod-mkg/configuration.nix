{ modulesPath, pkgs, ... }:

{
  imports = [
    "${modulesPath}/virtualisation/lxc-container.nix"
    ./incus.nix
    # Freenet node, seeded from the signed GitHub release like freenet-test-mkg.
    ./freenet-node.nix
  ];

  networking = {
    nftables.enable = true;
    dhcpcd.enable = false;
    useDHCP = false;
    useHostResolvConf = false;
  };

  systemd.network = {
    enable = true;
    networks."50-eth0" = {
      matchConfig.Name = "eth0";
      networkConfig = {
        DHCP = "ipv4";
        IPv6AcceptRA = true;
      };
      linkConfig.RequiredForOnline = "routable";
    };
  };

  nix.settings.experimental-features = [ "nix-command" "flakes" ];

  # /etc/nixos is a git repo (flakes only see tracked files).
  environment.systemPackages = [ pkgs.git ];

  # clover-search: continuous crawl, daily build + publish, seeding, weekly
  # GitHub source search. Secrets are root-only files read by systemd, never in
  # the Nix store.
  services.clover-search = {
    enable = true;
    signingKeyFile = "/var/lib/clover-search-secrets/publisher.key";
    environmentFile = "/var/lib/clover-search-secrets/env";
  };
  systemd.services.clover-search-crawl = {
    after = [ "freenet-node.service" ];
    wants = [ "freenet-node.service" ];
  };
  systemd.services.clover-search-seed = {
    after = [ "freenet-node.service" ];
    wants = [ "freenet-node.service" ];
  };
  systemd.tmpfiles.rules = [ "d /var/lib/clover-search-secrets 0700 root root -" ];

  system.stateVersion = "27.05";
}
