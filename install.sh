#!/usr/bin/env bash
set -euo pipefail

VERSION="${1:-latest}"
REPO="${REPO:-csr91/mdnav}"
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/bin}"
TMP_DIR="$(mktemp -d)"
ARCHIVE_PATH="$TMP_DIR/mdnav-linux-x86_64.tar.gz"
SHELL_NAME="$(basename "${SHELL:-}")"
RC_FILE=""

if [[ "$SHELL_NAME" == "bash" || "$SHELL_NAME" == "zsh" ]]; then
  RC_FILE="$HOME/.${SHELL_NAME}rc"
fi

cleanup() {
  rm -rf "$TMP_DIR"
  rm -f "$INSTALL_DIR/.mdnav.new.$$"
}
trap cleanup EXIT

# Direct release URLs, not the REST API: the API allows only 60 anonymous
# requests per hour per IP and answers 403 once they run out.
if [[ "$VERSION" == "latest" ]]; then
  DOWNLOAD_URL="https://github.com/$REPO/releases/latest/download/mdnav-linux-x86_64.tar.gz"
else
  DOWNLOAD_URL="https://github.com/$REPO/releases/download/$VERSION/mdnav-linux-x86_64.tar.gz"
fi

if ! curl -fsSL "$DOWNLOAD_URL" -o "$ARCHIVE_PATH"; then
  echo "No se pudo descargar mdnav-linux-x86_64.tar.gz de la release solicitada ($VERSION)." >&2
  echo "URL: $DOWNLOAD_URL" >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"
tar -xzf "$ARCHIVE_PATH" -C "$TMP_DIR"

# Copy next to the target and rename over it: writing into a binary that is
# running fails with "Text file busy", but replacing it by rename works, so
# an update goes through even with mdnav open in another terminal.
STAGED_PATH="$INSTALL_DIR/.mdnav.new.$$"
cp "$TMP_DIR/mdnav" "$STAGED_PATH"
chmod +x "$STAGED_PATH"
mv -f "$STAGED_PATH" "$INSTALL_DIR/mdnav"

case ":$PATH:" in
  *":$INSTALL_DIR:"*)
    echo "$INSTALL_DIR ya esta en PATH."
    ;;
  *)
    echo "mdnav instalado en $INSTALL_DIR"
    if [[ -n "$RC_FILE" ]]; then
      touch "$RC_FILE"
      if grep -Fq "$INSTALL_DIR" "$RC_FILE"; then
        echo "$RC_FILE ya contiene $INSTALL_DIR."
      else
        {
          echo
          echo "# mdnav"
          echo "export PATH=\"$INSTALL_DIR:\$PATH\""
        } >> "$RC_FILE"
        echo "Se agrego $INSTALL_DIR al PATH en $RC_FILE."
      fi
      echo "Para usarlo en esta terminal ejecuta:"
      echo "export PATH=\"$INSTALL_DIR:\$PATH\""
    else
      echo "Agrega esto a tu shell si queres usarlo globalmente:"
      echo "export PATH=\"$INSTALL_DIR:\$PATH\""
    fi
    ;;
esac

echo "Instalacion lista."
echo

if [[ -n "$RC_FILE" ]]; then
  if [ -t 0 ]; then
    read -r -p "Instalar shell hook para $SHELL_NAME (cd automatico con Shift+G)? [s/N] " resp
  else
    { read -r -p "Instalar shell hook para $SHELL_NAME (cd automatico con Shift+G)? [s/N] " resp </dev/tty; } 2>/dev/null || resp="n"
  fi
  if [[ "$resp" == "s" || "$resp" == "S" ]]; then
    HOOK_LINE="source <(\"$INSTALL_DIR/mdnav\" --shell-hook $SHELL_NAME)"
    if grep -Fq "$HOOK_LINE" "$RC_FILE"; then
      echo "El hook ya estaba instalado en $RC_FILE."
    else
      echo "$HOOK_LINE" >> "$RC_FILE"
      echo "Hook instalado en $RC_FILE. Abri una nueva terminal para activarlo."
    fi
  fi
else
  echo "Para habilitar cd automatico con Shift+G:"
  echo "  bash: echo 'source <(\"$INSTALL_DIR/mdnav\" --shell-hook bash)' >> ~/.bashrc"
  echo "  zsh:  echo 'source <(\"$INSTALL_DIR/mdnav\" --shell-hook zsh)' >> ~/.zshrc"
fi
