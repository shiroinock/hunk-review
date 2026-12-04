# hunk-review. `cargo test --workspace` runs in checkPhase, so building this also runs the tests.
{
  lib,
  stdenv,
  rustPlatform,
  pkg-config,
  makeWrapper,
  git,
  gh,
  ruby-lsp,
  typescript-language-server,
  typescript_5,
  nodejs,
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
      "lievre-gpui-0.0.0" = "sha256-Bax36As5Kmmujq3Zcl6S/fiaBpz4oDF5Ja6x+JDnChw=";
    };
  };
  cargoBuildFlags = [ "--workspace" ];
  # GPUI records the selectors used by the window tests only with debug assertions enabled.
  checkType = "debug";
  cargoTestFlags = [ "--workspace" ];
  nativeBuildInputs = [
    pkg-config
    makeWrapper
  ]
  ++ lib.optionals stdenv.hostPlatform.isLinux [ rustPlatform.bindgenHook ];
  buildInputs = lib.optionals stdenv.hostPlatform.isLinux linuxLibs;
  nativeCheckInputs = [
    git
    typescript-language-server
    typescript_5
    nodejs
  ];
  HUNK_REVIEW_TSSERVER = "${typescript_5}/lib/node_modules/typescript/lib/tsserver.js";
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
      --suffix PATH : ${
        lib.makeBinPath [
          ruby-lsp
          typescript-language-server
          nodejs
        ]
      } \
      --set-default HUNK_REVIEW_TSSERVER "$HUNK_REVIEW_TSSERVER" \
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
