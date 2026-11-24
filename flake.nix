{
  description = "cmlr: the two mail glue daemons, an outbound SMTP-to-HTTP-API bridge and an inbound HTTP-to-LMTP bridge. Deployed through nixmail.";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      lib = nixpkgs.lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAll = f: lib.genAttrs systems (s: f s nixpkgs.legacyPackages.${s});

      # Only the program sources: docs and CI edits do not rebuild the packages.
      srcOf =
        name:
        lib.fileset.toSource {
          root = ./${name};
          fileset = ./${name};
        };

      mkPackage =
        pkgs: name:
        pkgs.runCommand "cmlr-${name}" { } ''
          mkdir -p $out/share/cmlr/${name} $out/share/licenses/cmlr
          cp ${srcOf name}/bridge.py $out/share/cmlr/${name}/bridge.py
          cp ${./LICENSE} $out/share/licenses/cmlr/LICENSE
        '';
    in
    {
      packages = forAll (
        _: pkgs: {
          outbound-bridge = mkPackage pkgs "outbound-bridge";
          inbound-bridge = mkPackage pkgs "inbound-bridge";
        }
      );

      checks = forAll (
        _: pkgs:
        let
          # The inbound bridge is stdlib-only, by design; its suite too.
          inboundPython = pkgs.python3;
          # The outbound bridge speaks HTTP to providers and SMTP to the local mail server.
          outboundPython = pkgs.python3.withPackages (ps: [
            ps.httpx
            ps.aiosmtpd
          ]);

          pyTest =
            {
              name,
              python,
              src,
            }:
            pkgs.runCommand "cmlr-test-${name}" { nativeBuildInputs = [ python ]; } ''
              cp -r ${src}/. ./work
              chmod -R u+w ./work
              cd ./work
              export HOME=$PWD

              # httpx builds an SSL context the moment a client is constructed and reads
              # SSL_CERT_FILE to do it; point it at a real bundle. Nothing is fetched: every
              # relay is a stub and the sandbox has no network.
              export SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt

              # Explicit pipefail: a failing suite must not pass silently behind tee.
              set -o pipefail
              python3 -m unittest discover -p 'test_*.py' -v 2>&1 | tee ./log
              echo "--- ${name} suite passed ---" >> ./log
              cp ./log $out
            '';
        in
        {
          inbound-bridge-tests = pyTest {
            name = "inbound-bridge";
            python = inboundPython;
            src = srcOf "inbound-bridge";
          };
          outbound-bridge-tests = pyTest {
            name = "outbound-bridge";
            python = outboundPython;
            src = srcOf "outbound-bridge";
          };
        }
      );

      formatter = forAll (_: pkgs: pkgs.nixfmt-rfc-style);
    };
}
