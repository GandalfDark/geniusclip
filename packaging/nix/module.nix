self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.geniusclip;
in
{
  options.programs.geniusclip = {
    enable = lib.mkEnableOption "GeniusClip, an instant replay clip recorder";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.geniusclip;
      defaultText = lib.literalExpression "geniusclip from its flake";
      description = "The GeniusClip package to use.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
    # Lets it record a monitor without asking for a password every time. The
    # recorder is the one the app was built with: a stable channel's can be
    # too old for it.
    programs.gpu-screen-recorder = {
      enable = true;
      package = lib.mkDefault cfg.package.recorder;
    };
  };
}
