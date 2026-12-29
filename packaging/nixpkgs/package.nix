{
  lib,
  fetchFromGitHub,
  nix-update-script,
  rustPlatform,
  sqlite,
  versionCheckHook,
}:

rustPlatform.buildRustPackage (finalAttrs: {
  pname = "mdroots";
  version = "0.4.2";

  src = fetchFromGitHub {
    owner = "martintrojer";
    repo = "mdroots";
    tag = "v${finalAttrs.version}";
    hash = "sha256-W+iscm+Doytsl4jlU6tyiVEyb8OFZDYO/S6HcTOuGFs=";
  };

  cargoHash = "sha256-uYJr3V962ofVgSMxa97pQqIY4sdNsdbk+Vxi8aUBi8Q=";

  __structuredAttrs = true;
  strictDeps = true;

  buildInputs = [ sqlite ];

  cargoBuildFlags = [
    "--package"
    "mdroots-cli"
    "--bin"
    "mdroots"
  ];

  # Integration tests write large filesystem fixtures and spawn git; full suite runs in upstream CI.
  doCheck = false;

  nativeInstallCheckInputs = [ versionCheckHook ];
  doInstallCheck = true;

  passthru.updateScript = nix-update-script { };

  meta = {
    description = "Markdown and org language server and CLI with zero-config root discovery";
    homepage = "https://github.com/martintrojer/mdroots";
    changelog = "https://github.com/martintrojer/mdroots/blob/v${finalAttrs.version}/CHANGELOG.md";
    license = lib.licenses.mit;
    maintainers = with lib.maintainers; [ martintrojer ];
    mainProgram = "mdroots";
    platforms = lib.platforms.linux ++ lib.platforms.darwin;
  };
})
