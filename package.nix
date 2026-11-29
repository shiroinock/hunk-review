# hunk-review. `cargo test --workspace` runs in checkPhase, so building this also runs the tests.
{
  lib,
  stdenv,
  rustPlatform,
  pkg-config,
  makeWrapper,
  git,
  gh,
  wayland,
  libxkbcommon,
  libxcb,
  libx11,
  vulkan-loader,
  fontconfig,
  freetype,
  # lievre's fonts (the lievre flake's gpui.fonts).
  fonts,
}:
let
  # gpui's Linux backend (wgpu on Vulkan, Wayland and X11), as nixpkgs' zed-editor does.
  linuxLibs = [
    wayland
    libxkbcommon
    libxcb
    libx11
    vulkan-loader
    fontconfig
    freetype
  ];
in
rustPlatform.buildRustPackage {
  pname = "hunk-review";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./crates
    ];
  };
  cargoLock = {
    lockFile = ./Cargo.lock;
    # lievre-gpui is a git dependency (not on crates.io). Raise this with the rev in Cargo.toml.
    outputHashes = {
      "lievre-gpui-0.0.0" = "sha256-70hn72uy4uHszhd5/WBMb24y6RUK0HMy8ho/sVOT8YY=";
    };
  };
  cargoBuildFlags = [ "--workspace" ];
  cargoTestFlags = [ "--workspace" ];
  nativeBuildInputs = [
    pkg-config
    makeWrapper
  ]
  ++ lib.optionals stdenv.hostPlatform.isLinux [ rustPlatform.bindgenHook ];
  buildInputs = lib.optionals stdenv.hostPlatform.isLinux linuxLibs;
  # The core's tests run real git against a repository they make.
  nativeCheckInputs = [ git ];
  # macOS: gpui_platform's runtime_shaders (Cargo.toml) compiles the Metal shaders at run time,
  # so Xcode's metal is not needed and the build stays pure.
  # git and gh are needed, so they go in front of PATH (docs/design.md「PATH を先に、nix を予備に」).
  postFixup = ''
    wrapProgram $out/bin/hunk-review \
      --prefix PATH : ${
        lib.makeBinPath [
          git
          gh
        ]
      } \
      --set-default LIEVRE_FONT_DIR ${fonts} \
      ${lib.optionalString stdenv.hostPlatform.isLinux "--suffix LD_LIBRARY_PATH : ${lib.makeLibraryPath linuxLibs}"}
  '';
  meta = {
    description = "GitHub の PR を、ファイルの全文と hunk の単位で読む";
    homepage = "https://github.com/shiroinock/hunk-review";
    mainProgram = "hunk-review";
    platforms = [
      "aarch64-darwin"
      "x86_64-linux"
      "aarch64-linux"
    ];
  };
}
