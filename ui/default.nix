{ pkgs, remoteUnlock }:
let
  chrome = import ./browser.nix { inherit pkgs; };
  waySecure = pkgs.way-secure or (pkgs.callPackage ./way-secure.nix { });

  fontDefaults = pkgs.writeText "hostui-font-defaults.conf" ''
    <?xml version="1.0"?>
    <!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
    <fontconfig>
      <!-- Drop Fontconfig's platform font directories before our store dirs. -->
      <reset-dirs/>
      <alias binding="strong"><family>monospace</family><prefer><family>Liberation Mono</family></prefer></alias>
      <alias binding="strong"><family>sans-serif</family><prefer><family>Liberation Sans</family></prefer></alias>
      <alias binding="strong"><family>serif</family><prefer><family>Liberation Serif</family></prefer></alias>
    </fontconfig>
  '';

  # Use the rules from the same pin as labwc/foot, never the host's /etc/fonts.
  fontsConf = pkgs.makeFontsConf {
    fontDirectories = [
      "${pkgs.liberation_ttf}/share/fonts"
      "${pkgs.font-awesome}/share/fonts"
    ];
    impureFontDirectories = [ ];
    includes = [ "${pkgs.fontconfig.out}/etc/fonts/conf.d" fontDefaults ];
  };

  # Opt in from the host supervisor; the UI session never starts this.
  # Packaged as a separate buildEnv entry so share/mesh-init merges with remoteUnlock.
  hostBluezUnit = pkgs.writeTextDir "share/mesh-init/host-bluetooth/host-bluez.toml" ''
    [Service]
    Type = "exec"
    ExecStart = "${pkgs.bluez}/libexec/bluetooth/bluetoothd --nodetach"
    Restart = "on-failure"
    NoNewPrivileges = true
    PrivateTmp = true
    ProtectHome = "true"
    ProtectSystem = "strict"
    ReadWritePaths = ["/z/c/initos/bluetooth"]
    CapabilityBoundingSet = ["CAP_NET_ADMIN", "CAP_NET_RAW", "CAP_NET_BIND_SERVICE"]

    [Environment]
    STATE_DIRECTORY = "/z/c/initos/bluetooth"
  '';

  # Default /run/opengl-driver aggregation for Intel/Mesa hosts without
  # NixOS activation: Mesa (DRI, GBM, GLVND EGL, Vulkan ANV/HasVK),
  # VA-API (intel-media-driver + intel-vaapi-driver), Intel OpenCL /
  # Level Zero compute runtime, and the Level Zero loader.
  intelDriverPaths = with pkgs; [
    mesa
    intel-media-driver
    intel-vaapi-driver
    intel-compute-runtime
    level-zero
  ];

  graphics-drivers = pkgs.symlinkJoin {
    name = "graphics-drivers";
    paths = intelDriverPaths;
  };

  opengl-driver = pkgs.symlinkJoin {
    name = "initos-opengl-driver-intel";
    paths = intelDriverPaths;
  };

  # Opt-in user profile only: no services, PAM or setuid wrappers.
  hostui = pkgs.buildEnv {
    name = "initos-hostui";
    nativeBuildInputs = [ pkgs.makeWrapper ];
    # Extend this aggregate here; keep Chrome's wrapper/dependency bundle.
    paths = [
      chrome
      hostBluezUnit
      waySecure
      remoteUnlock
    ] ++ (with pkgs; [
      mesa # run/opengl-driver

      intel-gpu-tools
      level-zero
      clinfo
      intel-compute-runtime
      intel-media-driver

      # Desktop applications and their user-session helpers.
      labwc
      firefox
      foot
      waybar
      wofi
      fuzzel
      rofi
      alttab
      d-spy
      libinput
      libnotify
      swayidle
      wlopm
      dunst
      mako
      wayland-utils
      wlr-randr
      wdisplays
      # Binaries only: the user chooses how/when to start these.
      pipewire
      wireplumber
      alsa-ucm-conf
      wiremix
      pulsemixer
      pavucontrol
      xdg-desktop-portal
      xdg-desktop-portal-wlr
      dbus
      at-spi2-core
      # Clients require a host Bluetooth service and authorization.
      bluez
      blueman
      fontconfig
      liberation_ttf
      font-awesome
    ]);
    postBuild = ''
      # Use the bundle's card profiles on roots without ALSA UCM data.
      wrapProgram "$out/bin/wireplumber" \
        --set-default ALSA_CONFIG_UCM2 ${pkgs.alsa-ucm-conf}/share/alsa/ucm2
      mkdir -p "$out/etc/fonts"
      ln -s ${fontsConf} "$out/etc/fonts/fonts.conf"
      # Wrap the real shipped entry points; start-labwc comes from remoteUnlock
      # and launches labwc whose children inherit these matching Fontconfig rules.
      for app in labwc labnag foot footclient fuzzel waybar wofi rofi \
        d-spy wdisplays dunst mako \
        ${pkgs.lib.concatStringsSep " " (map (name: "fc-${name}") [
          "cache" "cat" "conflist" "list" "match" "pattern" "query" "scan" "validate"
        ])}; do
        wrapProgram "$out/bin/$app" \
          --set FONTCONFIG_FILE ${fontsConf} \
          --set FONTCONFIG_PATH ${pkgs.fontconfig.out}/etc/fonts
      done
    '';
  };
in
{
  inherit chrome hostui graphics-drivers opengl-driver;
  ui = hostui;
  browser = chrome;
  firefox = pkgs.firefox;
  way-secure = waySecure;
}
