# Linux x86-64 development shell for the opt-in in-process build.
{ pkgs, rustToolchain }:
let
  manifest = ../patches/v8-sandbox.json;
  pins = builtins.fromJSON (builtins.readFile manifest);
  fetch = name: pkgs.fetchurl {
    name = name + (if name == "gn" || name == "ninja" then ".zip" else ".tar.gz");
    inherit (pins.${name}) url sha256;
  };

  # Gitiles embeds request-time timestamps. Hash the same normalized tar
  # as the non-Nix preparation script, before extracting the vendor tree.
  vendor = pkgs.fetchurl {
    name = "chromium-vendor.tar";
    inherit (pins.chromium_vendor) url;
    sha256 = pins.chromium_vendor.normalized_sha256;
    downloadToTemp = true;
    postFetch = ''
      ${pkgs.python3}/bin/python3 ${../scripts/normalize-v8-sandbox-vendor.py} "$downloadedFile" "$out"
    '';
  };

  patched = name: pkgs.applyPatches {
    name = "${name}-sandbox";
    src = fetch name;
    patches = map (patch:
      let path = ../patches + "/${name}/${patch.file}";
      in if builtins.hashFile "sha256" path != patch.sha256
        then throw "Sandbox patch checksum mismatch: ${patch.file}"
        else path
    ) pins.${name}.patches;
    patchFlags = [ "-p1" "--fuzz=0" "--forward" "--batch" ];
    postPatch = pkgs.lib.optionalString (name == "rusty_v8") ''
      mkdir -p third_party/icu/common third_party/rust/chromium_crates_io/vendor
      tar -xf ${fetch "deno_core_icudata"} --strip-components=2 \
        -C third_party/icu/common --wildcards '*/src/icudtl.dat'
      tar -xf ${vendor} -C third_party/rust/chromium_crates_io/vendor
    '';
  };
in pkgs.mkShell {
  inputsFrom = [ (import ../shell.nix { inherit pkgs rustToolchain; }) ];
  packages = with pkgs; [ git strace ];
  # Cargo needs writable sources for the Chromium toolchain bootstrap.
  MCP_JS_V8_SOURCES = pkgs.linkFarm "v8-sandbox-sources" {
    inherit manifest;
    rusty_v8 = patched "rusty_v8";
    deno_core = patched "deno_core";
    gn = fetch "gn";
    ninja = fetch "ninja";
  };
  V8_FROM_SOURCE = "1";
  shellHook = ''
    unset RUSTY_V8_ARCHIVE RUSTY_V8_SRC_BINDING_PATH CLANG_BASE_PATH
    # Bindgen loads Chromium's libclang, which needs libz at runtime.
    export LD_LIBRARY_PATH=${pkgs.lib.makeLibraryPath [ pkgs.zlib ]}:$LD_LIBRARY_PATH
  '';
}
