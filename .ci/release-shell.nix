# The C compiler the release binaries are built with, for the TLS library. Same nixpkgs pin as the other repositories'
# check shells.
{ pkgs ? import (builtins.fetchTarball {
  url = "https://github.com/NixOS/nixpkgs/archive/b7c2ada94fe99c15b0dbcf4d11fd7850b957a436.tar.gz";
  sha256 = "sha256-IItrdb7Puk05RqOBWZYFC5X6Wl1sJmCfh5MWVHw5iMM=";
}) {} }:
pkgs.mkShell { nativeBuildInputs = [ pkgs.file ]; }
