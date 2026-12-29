{
  lib,
  fetchFromGitHub,
  nix-update-script,
  rustPlatform,
  versionCheckHook,
}:

rustPlatform.buildRustPackage (finalAttrs: {
  pname = "debrief";
  version = "0.6.10";

  src = fetchFromGitHub {
    owner = "martintrojer";
    repo = "debrief";
    tag = "v${finalAttrs.version}";
    hash = "sha256-K/ILCpVS8BX2RNyjq6UySVk6sFF2ljKwA1p0zzpvZAs=";
  };

  cargoHash = "sha256-hvzUQXVLY+UivSFE0rAKvrVSmHPYTNgpJW8+sKCaJPs=";

  __structuredAttrs = true;
  strictDeps = true;

  cargoBuildFlags = [
    "--package"
    "debrief"
  ];

  # Integration tests spawn git, jj, and tmux subprocesses.
  doCheck = false;

  nativeInstallCheckInputs = [ versionCheckHook ];
  versionCheckProgramArg = "--version";
  doInstallCheck = true;

  passthru.updateScript = nix-update-script { };

  meta = {
    description = "Catch up with what the agents committed, and answer back";
    homepage = "https://github.com/martintrojer/debrief";
    changelog = "https://github.com/martintrojer/debrief/blob/v${finalAttrs.version}/CHANGELOG.md";
    license = lib.licenses.mit;
    maintainers = with lib.maintainers; [ martintrojer ];
    mainProgram = "debrief";
    platforms = lib.platforms.unix;
  };
})
