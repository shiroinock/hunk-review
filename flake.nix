{
  description = "hunk-review: GitHub の PR を、ファイルの全文と hunk の単位で読む";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    # Only for lievre's fonts (fetched by hash from lievre-fonts' release). The Rust crate
    # lievre-gpui comes from Cargo.lock, at the commit Cargo.toml names.
    lievre = {
      url = "github:shiroinock/lievre";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      lievre,
    }:
    flake-utils.lib.eachSystem [ "aarch64-darwin" "x86_64-linux" "aarch64-linux" ] (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        inherit (pkgs) lib;
        fonts = lievre.packages.${system}.gpui.fonts;
        hunk-review = pkgs.callPackage ./package.nix { inherit fonts; };
      in
      {
        packages.default = hunk-review;
        apps.default = {
          type = "app";
          program = lib.getExe hunk-review;
          meta.description = "PR を開いて、全ファイルを全文で読む";
        };
        checks.default = hunk-review;
        devShells.default = pkgs.mkShell {
          inputsFrom = [ hunk-review ];
          packages = with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
            rust-analyzer
            git
            gh
            nixfmt
          ];
          LIEVRE_FONT_DIR = fonts;
        };
        formatter = pkgs.nixfmt-tree;
      }
    );
}
