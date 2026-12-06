{
  description = "mannd";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
  let
    system = "x86_64-linux";
    pkgs = nixpkgs.legacyPackages.${system};
  in {
    devShells.${system}.default = pkgs.mkShell {
      packages = with pkgs; [
	rustc
	cargo
	clippy
	bash
	rust-analyzer
	rustfmt
	wireguard-tools
      ];
      shellHook = ''
	echo $(rustc --version)
      '';
    };
  };
}
