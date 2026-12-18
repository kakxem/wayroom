{
  description = "wayroom — Background Wayland sessions for GUI automation";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      extraRustFlags = "-C link-arg=-Wl,--push-state,--no-as-needed -C link-arg=-lEGL -C link-arg=-lwayland-client -C link-arg=-Wl,--pop-state";
    in
    {
      devShells = forAllSystems (pkgs:
        let
          runtimeLibs = with pkgs; [
            wayland
            libxkbcommon
            libglvnd
            mesa
            libgbm
            pixman
            udev
          ];
        in
        {
          default = pkgs.mkShell {
            nativeBuildInputs = with pkgs; [
              cargo
              rustc
              pkg-config
              clang
              dbus
              at-spi2-core
              xwayland
              ffmpeg
            ];
            buildInputs = runtimeLibs;
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath runtimeLibs;
            RUSTFLAGS = extraRustFlags;
            WAYROOM_ATSPI_REGISTRYD = "${pkgs.at-spi2-core}/libexec/at-spi2-registryd";
          };
        });

      packages = forAllSystems (pkgs:
        let
          runtimeLibs = with pkgs; [
            wayland
            libxkbcommon
            libglvnd
            mesa
            libgbm
            pixman
            udev
          ];
        in
        {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "wayroom";
            version = "0.1.0";
            src = ./.;
            cargoLock = {
              lockFile = ./Cargo.lock;
              allowBuiltinFetchGit = true;
            };
            nativeBuildInputs = with pkgs; [ pkg-config makeWrapper ];
            buildInputs = runtimeLibs;
            RUSTFLAGS = extraRustFlags;
            postInstall = ''
              mkdir -p $out/share/doc/wayroom
              cp -r LICENSE LICENSES README.md assets docs skills $out/share/doc/wayroom/
              wrapProgram $out/bin/wayroom \
                --set-default WAYROOM_ATSPI_REGISTRYD "${pkgs.at-spi2-core}/libexec/at-spi2-registryd" \
                --prefix PATH : "${pkgs.lib.makeBinPath [ pkgs.dbus pkgs.xwayland pkgs.ffmpeg pkgs.fontconfig ]}" \
                --set-default WAYROOM_FALLBACK_FONT "${pkgs.dejavu_fonts.minimal}/share/fonts/truetype/DejaVuSans.ttf"
            '';
          };
        });
    };
}
