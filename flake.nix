{
  description = "Lente native Kubernetes workbench for Nix and NixOS";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      lente = pkgs.callPackage ./nix/package.nix { };
    in
    {
      packages.${system} = {
        inherit lente;
        default = lente;
      };

      apps.${system}.default = {
        type = "app";
        program = "${lente}/bin/lente";
        meta.description = lente.meta.description;
      };

      overlays.default = final: _prev: {
        lente = final.callPackage ./nix/package.nix { };
      };

      checks.${system} = {
        package = lente;
        runtime = pkgs.callPackage ./nix/check.nix { inherit lente; };
        formatting = pkgs.runCommand "lente-nix-formatting" { nativeBuildInputs = [ pkgs.nixfmt ]; } ''
          nixfmt --check ${./flake.nix} ${./nix/package.nix} ${./nix/check.nix}
          touch "$out"
        '';
      };

      formatter.${system} = pkgs.nixfmt-tree;
    };
}
