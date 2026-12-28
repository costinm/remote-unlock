{ pkgs, remoteUnlock }:
let
  # Lean satellite bundle: Pi Wyoming satellite + librespot + mesh-mic.
  voice-satellite = pkgs.symlinkJoin {
    name = "mesh-voice-satellite";
    paths = [
      remoteUnlock
      pkgs.wyoming-satellite
      pkgs.librespot
    ];
  };

  # Linux voice hub bundle.
  voice-hub = pkgs.symlinkJoin {
    name = "mesh-voice-hub";
    paths = [
      remoteUnlock
      pkgs.wyoming-openwakeword
      pkgs.whisper-cpp
      pkgs.librespot
      pkgs.curl
    ];
  };
in
{
  inherit voice-satellite voice-hub;
  librespot = pkgs.librespot;
}
