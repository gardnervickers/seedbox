# drgn, the programmable kernel debugger the guest-inspect scripts run in.
# nixpkgs does not package it; this builds a release from source. Linux only.
{ pkgs }:
pkgs.python3Packages.buildPythonApplication rec {
  pname = "drgn";
  version = "0.0.33";
  pyproject = true;
  src = pkgs.fetchFromGitHub {
    owner = "osandov";
    repo = "drgn";
    rev = "v${version}";
    hash = "sha256-uEh5pSp38qt3oZ4cnOaOmozh9EdJbaUoZb5E67kzdyU=";
  };
  build-system = [ pkgs.python3Packages.setuptools ];
  nativeBuildInputs = with pkgs; [ autoconf automake libtool pkg-config gawk ];
  buildInputs = with pkgs; [ elfutils zlib xz bzip2 zstd ];
  # The test suite needs a kernel to attach to.
  doCheck = false;
}
