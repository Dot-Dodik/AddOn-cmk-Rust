#!/usr/bin/env bash
set -euo pipefail

SITE="${1:-cmk}"
NOC_URL="${2:-}"
SITE_ROOT="/omd/sites/${SITE}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [[ ! -d "${SITE_ROOT}" ]]; then
  echo "[ERROR] OMD site '${SITE}' tidak ditemukan di ${SITE_ROOT}."
  ls -1 /omd/sites 2>/dev/null || true
  echo "Gunakan: bash install_cmk_rust.sh <nama_site> [url_noc_opsional]"
  exit 1
fi

if [[ ! -f "${SCRIPT_DIR}/cmk_excel_exporter" ]]; then
  echo "[ERROR] Binary statis Rust '${SCRIPT_DIR}/cmk_excel_exporter' belum ditemukan."
  echo "Salin bundel pre-built dari container 'checkmk-noc-rust:/opt/cmk-addon' terlebih dahulu."
  exit 1
fi

TARGET_DIR="${SITE_ROOT}/local/share/cmk_excel"
APACHE_CONF="${SITE_ROOT}/etc/apache/conf.d/cmk_excel.conf"
NOC_CONF="${SITE_ROOT}/etc/cmk_noc_url.conf"
VIEWS_DIR="${SITE_ROOT}/local/share/check_mk/web/plugins/views"
SIDEBAR_DIR="${SITE_ROOT}/local/share/check_mk/web/plugins/sidebar"
WATO_DIR="${SITE_ROOT}/local/share/check_mk/web/plugins/wato"

echo "[1/4] Memasang binary statis Rust Exporter ke ${TARGET_DIR}/index.cgi ..."
mkdir -p "${TARGET_DIR}"
cp "${SCRIPT_DIR}/cmk_excel_exporter" "${TARGET_DIR}/index.cgi"
chmod 755 "${TARGET_DIR}/index.cgi"
chown -R "${SITE}:${SITE}" "${TARGET_DIR}"

echo "[2/4] Memasang konfigurasi Apache CGI di ${APACHE_CONF} ..."
cat > "${APACHE_CONF}" <<EOF
# Checkmk Rust Static Historical Excel (.xlsx) & RRD Exporter
ScriptAlias /${SITE}/cmk_excel "${TARGET_DIR}/index.cgi"

<Directory "${TARGET_DIR}">
    Options +ExecCGI
    AddHandler cgi-script .cgi
    CGIPassAuth On
    Require all granted
    SetEnv OMD_SITE "${SITE}"
    SetEnv OMD_ROOT "${SITE_ROOT}"
</Directory>
EOF
chown "${SITE}:${SITE}" "${APACHE_CONF}"

if [[ -n "${NOC_URL}" ]]; then
  if [[ "${NOC_URL}" == "auto" ]]; then
    rm -f "${NOC_CONF}"
  else
    printf '%s\n' "${NOC_URL}" > "${NOC_CONF}"
    chown "${SITE}:${SITE}" "${NOC_CONF}"
    chmod 644 "${NOC_CONF}"
  fi
fi

echo "[3/4] Memasang hook menu Checkmk (Export > Data & 2 Ikon Sidebar Kiri) ..."
mkdir -p "${VIEWS_DIR}" "${SIDEBAR_DIR}" "${WATO_DIR}"
for dir in "${VIEWS_DIR}" "${SIDEBAR_DIR}" "${WATO_DIR}"; do
  cp "${SCRIPT_DIR}/cmk_addon_menu.py" "${dir}/cmk_excel_addon.py"
  sed -i 's/\r$//' "${dir}/cmk_excel_addon.py"
  chmod 644 "${dir}/cmk_excel_addon.py"
done
chown -R "${SITE}:${SITE}" "${VIEWS_DIR}" "${SIDEBAR_DIR}" "${WATO_DIR}"

su - "${SITE}" -c "python3 -m py_compile '${VIEWS_DIR}/cmk_excel_addon.py'"

echo "[4/4] Me-restart Apache untuk site '${SITE}' ..."
if command -v omd >/dev/null 2>&1; then
  su - "${SITE}" -c "omd restart apache" || omd restart "${SITE}" apache
fi

echo ""
echo "================================================================"
echo " CHECKMK RUST EXPORTER & SIDEBAR ADD-ON BERHASIL DIPASANG!"
echo " 1. Portal Exporter Rust : http://<IP-SERVER-CHECKMK>:8081/${SITE}/cmk_excel"
echo " 2. Menu Dropdown Atas   : Export -> Data -> Export Excel (.xlsx)"
echo " 3. Sidebar Kiri (Icon)  : Excel Exporter & NOC Command Center"
echo "================================================================"
