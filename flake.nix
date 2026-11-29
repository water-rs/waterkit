{
  description = "Locked Linux native and headless display dependencies for WaterKit CI and development";

  inputs = {
    # Pin stable NixOS (glibc 2.42) rather than rolling nixos-unstable (glibc 2.43+):
    # glibc 2.43+ versions standard libm symbols (acosf/asinf/atan2f/cosh/sinh) that
    # rustup's host-glibc rustc cannot dlopen when loading proc-macro .so crates on Ubuntu 24.04.
    nixpkgs.url = "https://channels.nixos.org/nixos-26.05/nixexprs.tar.xz";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system);
    in
    {
      devShells = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          inherit (pkgs) lib;

          rpathFlags = pkgsList:
            lib.concatMapStringsSep " " (p: "-rpath ${lib.getLib p}/lib") pkgsList;

          linuxLibs = [
            pkgs.wayland
            pkgs.wayland-protocols
            pkgs.libxkbcommon
            pkgs.alsa-lib
            pkgs.libva
            pkgs.libgbm
            pkgs.mesa
            pkgs.libglvnd
            pkgs.pipewire
            pkgs.libxcb
          ];

          linuxRpathLibs = [
            pkgs.wayland
            pkgs.libxkbcommon
            pkgs.alsa-lib
            pkgs.libva
            pkgs.libgbm
            pkgs.mesa
            pkgs.libglvnd
            pkgs.pipewire
            pkgs.libxcb
          ];

          x11DisplayTools = [
            pkgs.xorg-server
            pkgs.xvfb-run
            pkgs.xauth
            pkgs.xclip
          ];

          waylandCompositorTools = [
            pkgs.weston
          ];

          waylandDataControlTools = [
            pkgs.sway
            pkgs.wl-clipboard
          ];
        in
        {
          default = pkgs.mkShell {
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.nasm
            ] ++ x11DisplayTools ++ waylandCompositorTools ++ waylandDataControlTools;
            buildInputs = linuxLibs;
            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            NIX_LDFLAGS = rpathFlags linuxRpathLibs;
          };

          linux-deps = pkgs.mkShell {
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.nasm
            ];
            buildInputs = linuxLibs;
            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            WATERKIT_NIX_RPATH_LDFLAGS = rpathFlags linuxRpathLibs;
          };

          x11-display = pkgs.mkShellNoCC {
            packages = x11DisplayTools;
          };

          wayland-compositor = pkgs.mkShellNoCC {
            packages = waylandCompositorTools;
          };

          wayland-data-control = pkgs.mkShellNoCC {
            packages = waylandDataControlTools;
          };
        }
      );
    };
}
