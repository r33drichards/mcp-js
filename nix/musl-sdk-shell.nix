{ pkgs, rustToolchain, rustyV8Version }:
let
  target = "x86_64-unknown-linux-musl";
  cross = pkgs.pkgsCross.musl64;
  cc = cross.stdenv.cc;
  tools = "${cc}/bin/${cc.targetPrefix}";
  archiveBase = "https://github.com/denoland/rusty_v8/releases/download/v${rustyV8Version}";
  # Chromium's Clang and bindgen both expect a conventional sysroot.
  # The snapshot generator and build tools still run on the glibc host.
  sysroot = pkgs.runCommand "mcp-v8-musl-sysroot" {} ''
    mkdir -p "$out/usr/include" "$out/usr/lib"
    cp -RL ${cc.libc.dev}/include/. "$out/usr/include/"
    for dir in linux asm asm-generic; do
      if [ ! -d "$out/usr/include/$dir" ]; then
        cp -RL ${pkgs.linuxHeaders}/include/$dir "$out/usr/include/"
      fi
    done
    cp -RL ${cc.libc}/lib/. "$out/usr/lib/"
  '';
in
pkgs.mkShell {
  nativeBuildInputs = [
    (rustToolchain.override { targets = [ target ]; })
    cc
    pkgs.cmake
    pkgs.ninja
    pkgs.perl
    pkgs.pkg-config
    pkgs.git
    pkgs.python3
    pkgs.curl
    pkgs.patch
    pkgs.patchelf
  ];

  RUSTY_V8_MUSL_SYSROOT = sysroot;
  shellHook = ''
    export LD_LIBRARY_PATH=${pkgs.lib.makeLibraryPath [ pkgs.zlib ]}:$LD_LIBRARY_PATH
  '';
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = "${tools}cc";
  # A UniFFI cdylib must use the same dynamic musl libc as its host process.
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS = "-C target-feature=-crt-static";
  CC_x86_64_unknown_linux_musl = "${tools}cc";
  CXX_x86_64_unknown_linux_musl = "${tools}c++";
  AR_x86_64_unknown_linux_musl = "${cc.bintools}/bin/${cc.targetPrefix}ar";

  # Only the explicit legacy build and benchmark baseline use upstream V8.
  LEGACY_V8_ARCHIVE = pkgs.fetchurl {
    url = "${archiveBase}/librusty_v8_release_${target}.a.gz";
    hash = "sha256-aPKE+4GEufno1+I7jyZ12+Rk9D93wL8VL3Bb9+rSlVg=";
  };
  LEGACY_V8_SRC_BINDING_PATH = pkgs.fetchurl {
    url = "${archiveBase}/src_binding_release_${target}.rs";
    hash = "sha256-Pk1f7Nvg+YpgF+adfKglGad/sDLF615M2+zdPi7FGdU=";
  };
}
