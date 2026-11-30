{
  description = "freenet-prod-mkg (incus atlas): Freenet node + clover-search crawler/publisher";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    clover-search.url = "github:free-network/clover-search";
  };

  outputs = { nixpkgs, clover-search, ... }: {
    nixosConfigurations.freenet-prod-mkg = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        clover-search.nixosModules.default
        ./configuration.nix
      ];
    };
  };
}
