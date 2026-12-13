{ pkgs, remoteUnlock }:
let
  sttHelper = pkgs.runCommand "mesh-stt-helper" {
    nativeBuildInputs = [ pkgs.makeWrapper ];
  } ''
    mkdir -p "$out/bin"
    install -m 0755 ${../scripts/mesh-stt} "$out/bin/mesh-stt"
    wrapProgram "$out/bin/mesh-stt" \
      --prefix PATH : ${pkgs.lib.makeBinPath [ pkgs.curl pkgs.python3 pkgs.whisper-cpp ]}
  '';

  # Lean satellite bundle: Pi Wyoming satellite + librespot + mesh-mic.
  voice-satellite = pkgs.symlinkJoin {
    name = "mesh-voice-satellite";
    paths = [
      remoteUnlock
      pkgs.wyoming-satellite
      pkgs.librespot
    ];
  };

  # Linux voice hub bundle: mesh-mic + wyoming-openwakeword + whisper-cpp + librespot + curl/STT helpers.
  voice-hub = pkgs.symlinkJoin {
    name = "mesh-voice-hub";
    paths = [
      remoteUnlock
      pkgs.wyoming-openwakeword
      pkgs.whisper-cpp
      pkgs.librespot
      pkgs.curl
      sttHelper
    ];
  };
in
{
  inherit voice-satellite voice-hub;
  librespot = pkgs.librespot;
}
