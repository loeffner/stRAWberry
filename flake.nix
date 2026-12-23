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
            colour = lib.types.strMatching "#[0-9a-fA-F]{6}";
            # Each option is written as `name = #rrggbb` to the theme file.
            themeOption = default: description: lib.mkOption {
              type = colour;
              inherit default description;
            };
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
              theme = {
                background = themeOption "#1d2021" "Photo area and browser body.";
                panel = themeOption "#282828" "Status bar, footers, the scene overview header.";
                card = themeOption "#3c3836" "Placeholders and thumbnail frames.";
                divider = themeOption "#504945" "Separators and the stack edges behind multi-photo scenes.";
                text = themeOption "#ebdbb2" "Primary text.";
                text_mid = themeOption "#a89984" "Secondary labels.";
                text_dim = themeOption "#928374" "Dimmed text: counts, hints, empty states.";
                accent = themeOption "#458588" "Selection and folders.";
                highlight = themeOption "#d79921" "Raw files, the current scene, messages.";
                danger = themeOption "#fb4934" "Errors.";
              };
            };

            config = lib.mkIf cfg.enable {
              home.packages = [ cfg.package ];

              # Defaults are the Gruvbox palette of the desktop (mushell's
              # config/palette.json), so the app matches it out of the box.
              xdg.configFile."strawberry/theme".text =
                lib.concatStringsSep "\n" (lib.mapAttrsToList (name: value: "${name} = ${value}") cfg.theme)
                + "\n";
            };
          };
      };
}
