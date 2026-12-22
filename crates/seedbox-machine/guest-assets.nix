# Offline TCG guest asset directory consumed by machine::tcg::Factory.
# All inputs are already-built guest files. Host worker/QEMU executables stay separate.
{ pkgs, kernel, init, commandLine, firmware }:
pkgs.runCommand "seedbox-machine-tcg-guest-assets" {
  nativeBuildInputs = [ pkgs.python3 ];
} ''
  python3 ${./guest-assets.py} \
    --kernel ${kernel} --init ${init} \
    --command-line-file ${pkgs.writeText "kernel-command-line" commandLine} \
    --firmware ${firmware} --output "$out"
''
