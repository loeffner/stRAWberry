{
  description = "stRAWberry - a fast, keyboard-driven culling tool for raw photos";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    (flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };
        lib = pkgs.lib;

        # Libraries that winit / glutin dlopen() at runtime.
        runtimeLibs = with pkgs; [
          wayland
          libxkbcommon
          libGL
          vulkan-loader
          libx11
          libxcursor
          libxi
          libxrandr
        ];

        # `y` copies to the clipboard through these (Wayland / X11).
        clipboardTools = with pkgs; [ wl-clipboard xclip ];

        buildInputs = with pkgs; [ libjpeg_turbo libraw ];
        # bindgenHook: generates the LibRaw bindings (provides libclang).
        nativeBuildInputs = with pkgs; [ pkg-config rustPlatform.bindgenHook ];

        strawberry = pkgs.rustPlatform.buildRustPackage {
          pname = "strawberry";
          version = "0.1.0";
          src = lib.cleanSourceWith {
            src = ./.;
            filter = path: type:
              let base = baseNameOf path; in
              !(base == "target" || base == "testdata" || base == "result");
          };
          cargoLock.lockFile = ./Cargo.lock;
          inherit buildInputs;
          nativeBuildInputs = nativeBuildInputs ++ [ pkgs.makeWrapper ];
          # Unit tests run; the sample-file test skips itself without testdata/.
          doCheck = true;
          postFixup = ''
            patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/strawberry
            wrapProgram $out/bin/strawberry --prefix PATH : ${lib.makeBinPath clipboardTools}
          '';
          meta.mainProgram = "strawberry";
        };
      in
      {
        packages.default = strawberry;
        apps.default = flake-utils.lib.mkApp { drv = strawberry; };

        devShells.default = pkgs.mkShell {
          inherit buildInputs;
          nativeBuildInputs = nativeBuildInputs ++ (with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
            rust-analyzer
          ]) ++ clipboardTools;
          LD_LIBRARY_PATH = lib.makeLibraryPath runtimeLibs;
        };
      })) // {
        # Home Manager: `programs.strawberry.enable = true;`
        homeManagerModules.default = { config, lib, pkgs, ... }:
          let
            cfg = config.programs.strawberry;
          in
          {
            options.programs.strawberry = {
              enable = lib.mkEnableOption "stRAWberry, a fast keyboard-driven raw culling tool";
              package = lib.mkOption {
                type = lib.types.package;
                default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
                defaultText = lib.literalExpression "strawberry.packages.<system>.default";
                description = "The stRAWberry package to install.";
              };
            };

            config = lib.mkIf cfg.enable {
              home.packages = [ cfg.package ];
            };
          };
      };
}
