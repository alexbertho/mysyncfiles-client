#!/bin/sh
# Standalone client installer. Releases come from the client repository;
# the synchronization server is selected independently by the user.
set -eu

SERVER_URL=${MYSYNC_SERVER_URL:-}
RELEASE_BASE=https://github.com/alexbertho/mysyncfiles-client/releases/latest/download
PUBLIC_KEY_HEX='e0f2a53834504d9a3907062f5c51963051d6cca9107d04896bd383a29476dc30'

if [ -t 1 ] && [ -z "${NO_COLOR+x}" ] && [ "${TERM:-dumb}" != dumb ]; then
    blue=$(printf '\033[34m')
    green=$(printf '\033[32m')
    yellow=$(printf '\033[33m')
    red=$(printf '\033[31m')
    reset=$(printf '\033[0m')
else
    blue= green= yellow= red= reset=
fi

say() { printf '%s\n' "$*"; }
step() { printf '\n%s[%s]%s %s\n' "$blue" "$1" "$reset" "$2"; }
ok() { printf '%s[ok]%s %s\n' "$green" "$reset" "$*"; }
warn() { printf '%s[!]%s %s\n' "$yellow" "$reset" "$*" >&2; }
die() { printf '%s[error]%s %s\n' "$red" "$reset" "$*" >&2; exit 1; }

web_status=${MYSYNC_WEB_STATUS:-}
case "$web_status" in
    ''|true|false) ;;
    *) die 'MYSYNC_WEB_STATUS must be true or false.' ;;
esac
web_permissions=${MYSYNC_WEB_PERMISSIONS:-}
case "$web_permissions" in
    ''|true|false) ;;
    *) die 'MYSYNC_WEB_PERMISSIONS must be true or false.' ;;
esac
[ -z "$web_status" ] || [ -z "$web_permissions" ] || die 'Choose either MYSYNC_WEB_PERMISSIONS or MYSYNC_WEB_STATUS.'

say '  /\/\  MySyncFiles'
say ' /_/\_\ Client setup'
say
say 'The installer verifies a signed release before running it.'

if [ -z "$SERVER_URL" ]; then
    [ -t 1 ] && [ -r /dev/tty ] || die 'Set MYSYNC_SERVER_URL to the HTTPS server URL, or rerun in a terminal.'
    printf 'Server HTTPS URL: ' >/dev/tty
    IFS= read -r SERVER_URL </dev/tty || die 'Cannot read the server URL.'
fi
case "$SERVER_URL" in
    https://*) ;;
    *) die 'The server must have a configured HTTPS public URL.' ;;
esac
[ "$(uname -s)" = Linux ] || die 'This installer supports Linux only.'
case "$(uname -m)" in
    x86_64) target=linux-x86_64 ;;
    aarch64|arm64) target=linux-aarch64 ;;
    *) die 'Unsupported CPU architecture; use Linux x86-64 or AArch64.' ;;
esac
[ -n "${HOME:-}" ] || die 'HOME is not set.'

distribution=other
if [ -r /etc/os-release ]; then
    # os-release is a root-owned shell-compatible file on supported systems.
    . /etc/os-release
    case "${ID:-}:${VERSION_ID:-}:${ID_LIKE:-}" in
        debian:*:*|ubuntu:*:*) distribution=debian ;;
        arch:*:*|*:arch|*:arch\ *) distribution=arch ;;
        *) case " ${ID_LIKE:-} " in *' arch '*) distribution=arch ;; *' debian '*) distribution=debian ;; esac ;;
    esac
fi
step 1 "Checking $target on ${PRETTY_NAME:-Linux}"
say 'The client will probe the TPM before installation.'

offer_packages() {
    packages=$1
    case "$distribution" in
        debian) package_command="sudo apt-get install --no-install-recommends $packages" ;;
        arch) package_command="sudo pacman -S --needed $packages" ;;
        *) die "Install $packages with your package manager, then retry." ;;
    esac
    [ -t 1 ] && [ -r /dev/tty ] && [ -w /dev/tty ] || die "Missing system packages. Run: $package_command; then rerun this installer."
    command -v sudo >/dev/null 2>&1 || die "sudo is unavailable; install $packages manually."
    printf 'Install system packages with sudo (%s)? [y/N] ' "$packages" >/dev/tty
    answer=
    IFS= read -r answer </dev/tty || true
    case "$answer" in
        y|Y|yes|YES) ;;
        *) die 'No system packages were changed. Install the missing packages and retry.' ;;
    esac
    case "$distribution" in
        debian)
            sudo apt-get update || die 'Package index update failed; resolve the package manager error above, then rerun this installer.'
            # The package list is fixed by this script, never obtained from a download.
            sudo apt-get install -y --no-install-recommends $packages || die 'Package installation failed; resolve the error above, then rerun this installer.'
            ;;
        arch) sudo pacman -S --needed $packages || die 'Package installation failed; resolve the error above, then rerun this installer.' ;;
    esac
}

require_tools() {
    missing_tools= packages=
    for required_tool do
        if ! command -v "$required_tool" >/dev/null 2>&1; then
            missing_tools="$missing_tools $required_tool"
            case "$required_tool" in
                python3)
                    if [ "$distribution" = arch ]; then package=python; else package=python3; fi
                    ;;
                flock) package=util-linux ;;
                systemctl) package=systemd ;;
                tpm2_*) package=tpm2-tools ;;
                *) package=$required_tool ;;
            esac
            case " $packages " in *" $package "*) ;; *) packages="${packages:+$packages }$package" ;; esac
        fi
    done
    if [ -n "$missing_tools" ]; then
        warn "Missing tools:$missing_tools"
        offer_packages "$packages"
    fi
    for required_tool do
        command -v "$required_tool" >/dev/null 2>&1 || die "Still missing $required_tool after dependency setup; check your package manager output."
    done
}

if [ -e /dev/tpmrm0 ] && { [ ! -r /dev/tpmrm0 ] || [ ! -w /dev/tpmrm0 ]; }; then
    device_group=$(stat -c %G /dev/tpmrm0 2>/dev/null || true)
    device_mode=$(stat -c %A /dev/tpmrm0 2>/dev/null || true)
    case "$device_group:$device_mode" in
        tss:????rw*)
            case " $(id -nG) " in
                *' tss '*) die 'Cannot access /dev/tpmrm0 despite active tss group membership; check device permissions and ACLs.' ;;
            esac
            username=$(id -un)
            case " $(id -nG "$username") " in
                *' tss '*) die 'The tss group is already assigned; sign out and back in (or reboot), then rerun this installer.' ;;
            esac
            command -v sudo >/dev/null 2>&1 || die "Cannot access /dev/tpmrm0. Ask an administrator to run: usermod -aG tss $username; then sign out and back in."
            [ -t 1 ] && [ -r /dev/tty ] && [ -w /dev/tty ] || die "Cannot access /dev/tpmrm0. Run sudo usermod -aG tss $username, sign out and back in, then retry."
            printf 'Add %s to the tss group with sudo? [y/N] ' "$username" >/dev/tty
            answer=
            IFS= read -r answer </dev/tty || true
            case "$answer" in
                y|Y|yes|YES)
                    sudo usermod -aG tss "$username" || die 'Could not update the tss group membership.'
                    die 'Added the tss group. Sign out and back in (or reboot), then rerun this installer.'
                    ;;
                *) die "TPM access is required. Run sudo usermod -aG tss $username, sign out and back in, then retry." ;;
            esac
            ;;
        *) die 'Cannot read and write /dev/tpmrm0; check its permissions and your active groups.' ;;
    esac
fi

require_tools curl python3 openssl flock systemctl

config_dir="${XDG_CONFIG_HOME:-$HOME/.config}/mysync"
profile=${MYSYNC_PROFILE:-}
default_profile=$(python3 - "$SERVER_URL" <<'PYPROFILE'
import re, sys, urllib.parse
url = urllib.parse.urlsplit(sys.argv[1])
if url.scheme != 'https' or not url.hostname or url.username or url.password or url.query or url.fragment or url.path not in ('', '/'):
    raise SystemExit('Server URL must be an HTTPS origin without credentials or a path.')
print(re.sub(r'[^a-zA-Z0-9_-]', '-', url.netloc)[:48])
PYPROFILE
) || die 'Invalid server URL.'
profile=${profile:-$default_profile}
case "$profile" in ''|*[!a-zA-Z0-9_-]*) die 'Invalid profile name; use letters, digits, hyphens or underscores.' ;; esac
[ "${#profile}" -le 48 ] || die 'Profile name is too long.'
# The legacy single-profile location remains readable by daemon --all. Explicit
# default keeps its migration path; new connections use independent files.
if [ "$profile" = default ]; then
    config_file="$config_dir/config.json"
else
    config_dir="$config_dir/profiles"
    config_file="$config_dir/$profile.json"
fi

tmp=$(mktemp -d "${TMPDIR:-/tmp}/mysync-install.XXXXXXXX") || die 'Cannot create a private temporary directory.'
staged=
cleanup() {
    [ -z "$staged" ] || rm -f -- "$staged"
    rm -rf -- "$tmp"
}
trap cleanup EXIT HUP INT TERM
chmod 700 "$tmp"

fetch() {
    address=$1 destination=$2 limit=$3 timeout=$4
    missing_message=${5:-}
    download_failed=0
    status=$(curl --fail --silent --show-error --proto '=https' --proto-redir '=https' --location --max-redirs 5 \
        --connect-timeout 10 --max-time "$timeout" --max-filesize "$limit" \
        --output "$destination" --write-out '%{http_code}' "$address") || download_failed=1
    if [ "$status" = 404 ] && [ -n "$missing_message" ]; then
        die "$missing_message"
    fi
    [ "$download_failed" = 0 ] || die "Download failed: $address"
    [ "$status" = 200 ] || die "Server returned HTTP $status for $address (HTTPS redirects are limited to five)."
}

step 2 'Downloading signed release metadata'
base="$RELEASE_BASE"
fetch "$base/latest-$target.signed.json" "$tmp/latest.signed.json" 32768 30 \
    "Signed release metadata is unavailable for $target (HTTP 404). The repository maintainer must publish a signed client release with latest-$target.signed.json and its matching binary, marked as latest. See https://github.com/alexbertho/mysyncfiles-client/blob/main/docs/releases.md"
    if ! python3 - "$tmp" "$PUBLIC_KEY_HEX" <<'PY'
import base64, binascii, json, pathlib, re, sys

directory, key = pathlib.Path(sys.argv[1]), sys.argv[2]
try:
    envelope = json.loads((directory / 'latest.signed.json').read_bytes())
    if not isinstance(envelope, dict) or set(envelope) != {'manifest', 'signature'}:
        raise ValueError('release envelope has unexpected fields')
    manifest = base64.b64decode(envelope['manifest'], validate=True)
    signature = envelope['signature']
    if len(manifest) > 16384 or not isinstance(signature, str) or not re.fullmatch(r'[0-9a-fA-F]{128}', signature):
        raise ValueError('invalid release envelope contents')
    if not re.fullmatch(r'[0-9a-fA-F]{64}', key):
        raise ValueError('invalid embedded release public key')
except (OSError, ValueError, TypeError, binascii.Error, json.JSONDecodeError) as error:
    raise SystemExit(f'Invalid release envelope: {error}')
(directory / 'latest.json').write_bytes(manifest)
(directory / 'latest.sig').write_text(signature + '\n', encoding='ascii')
PY
    then
        die 'Cannot prepare release signature verification.'
    fi

if ! python3 - "$tmp" "$PUBLIC_KEY_HEX" "$target" <<'PY'
import json, pathlib, re, sys

directory, key, target = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3]
manifest_bytes = (directory / 'latest.json').read_bytes()
signature = (directory / 'latest.sig').read_text(encoding='ascii').strip()
if len(manifest_bytes) > 16384 or not re.fullmatch(r'[0-9a-fA-F]{128}', signature):
    raise SystemExit('Invalid release metadata or signature format.')
if not re.fullmatch(r'[0-9a-fA-F]{64}', key):
    raise SystemExit('Invalid embedded release public key.')
(directory / 'signed-payload').write_bytes(b'MySyncFiles release manifest v1\n' + manifest_bytes)
(directory / 'signature.bin').write_bytes(bytes.fromhex(signature))
(directory / 'public.der').write_bytes(bytes.fromhex('302a300506032b6570032100' + key))
PY
then
    die 'Cannot prepare release signature verification.'
fi
openssl pkeyutl -verify -pubin -keyform DER -inkey "$tmp/public.der" \
    -rawin -in "$tmp/signed-payload" -sigfile "$tmp/signature.bin" \
    >/dev/null 2>&1 || die 'Release signature is invalid; nothing was installed.'
ok 'Release signature verified.'

if ! python3 - "$tmp" "$target" <<'PY'
import json, pathlib, re, sys

directory, target = pathlib.Path(sys.argv[1]), sys.argv[2]
manifest = json.loads((directory / 'latest.json').read_bytes())
version = manifest.get('version')
artifact = manifest.get('artifact')
size = manifest.get('size')
digest = manifest.get('sha256')
if (manifest.get('target') != target
        or not isinstance(version, str)
        or not re.fullmatch(r'[0-9A-Za-z][0-9A-Za-z.+-]{0,80}', version)
        or not isinstance(artifact, str)
        or artifact != f'mysync-{version}-{target}'
        or not re.fullmatch(r'[0-9A-Za-z._-]{1,128}', artifact)
        or type(size) is not int or not 0 < size <= 64 * 1024 * 1024
        or not isinstance(digest, str)
        or not re.fullmatch(r'[0-9a-fA-F]{64}', digest)):
    raise SystemExit('Signed manifest has an invalid target, name, size or hash.')
(directory / 'fields').write_text(f'{version}\n{artifact}\n{size}\n{digest.lower()}\n')
PY
then
    die 'Signed release metadata is invalid.'
fi
version=$(sed -n '1p' "$tmp/fields")
artifact=$(sed -n '2p' "$tmp/fields")
size=$(sed -n '3p' "$tmp/fields")
digest=$(sed -n '4p' "$tmp/fields")

step 3 "Downloading MySyncFiles $version"
fetch "$base/$artifact" "$tmp/mysync" 67108864 900
if ! python3 - "$tmp/mysync" "$size" "$digest" <<'PY'
import hashlib, pathlib, sys

path, size, digest = pathlib.Path(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
if path.stat().st_size != size:
    raise SystemExit('Client size does not match the signed manifest.')
hasher = hashlib.sha256()
with path.open('rb') as source:
    for chunk in iter(lambda: source.read(1024 * 1024), b''):
        hasher.update(chunk)
if hasher.hexdigest() != digest:
    raise SystemExit('Client SHA-256 does not match the signed manifest.')
PY
then
    die 'Client integrity check failed; nothing was installed.'
fi
chmod 700 "$tmp/mysync"
if ! reported=$("$tmp/mysync" --version 2>"$tmp/probe-error"); then
    if command -v ldd >/dev/null 2>&1 && ldd "$tmp/mysync" 2>/dev/null | grep -q 'not found'; then
        case "$distribution" in
            debian) offer_packages 'tpm2-tools openssl' ;;
            arch)
                # Releases link OpenSSL 3, which Arch ships separately since OpenSSL 4.
                if ldd "$tmp/mysync" 2>/dev/null | grep -Eq 'lib(ssl|crypto)\.so\.3 => not found' &&
                    pacman -Si openssl-3 >/dev/null 2>&1; then
                    offer_packages 'tpm2-tss openssl-3'
                else
                    offer_packages 'tpm2-tss openssl'
                fi
                ;;
            *) die 'Signed client needs native TPM/OpenSSL libraries; install them using your distribution package manager, then retry.' ;;
        esac
        reported=$("$tmp/mysync" --version) || die 'Signed client still cannot run after installing native libraries.'
    else
        die 'Signed client cannot run here. Check native library and glibc compatibility.'
    fi
fi
[ "$reported" = "mysync $version" ] || die 'Signed client reports a different version.'
setup_help=$("$tmp/mysync" setup --help 2>/dev/null) || die 'The signed client release lacks the setup command; ask the administrator to publish a newer signed client.'
supports_web_status=0
case "$setup_help" in *--web-status*) supports_web_status=1 ;; esac
supports_web_permissions=0
case "$setup_help" in *--web-permissions*) supports_web_permissions=1 ;; esac
if [ "$supports_web_permissions" = 0 ]; then
    [ -z "$web_permissions" ] || die 'The signed client lacks --web-permissions; ask the administrator to publish a signed client with this option.'
    warn 'This signed client cannot configure all browser permissions during setup; a newer signed client is required for that choice.'
fi
if [ "$supports_web_status" = 0 ]; then
    [ -z "$web_status" ] || die 'The signed client lacks --web-status; ask the administrator to publish MySyncFiles 0.3.8 or newer.'
    warn 'This signed client does not offer the browser status setting; it requires MySyncFiles 0.3.8 or newer.'
fi
ok 'Binary integrity and compatibility verified.'

recover_ek_certificate() {
    warn 'The TPM is reachable, but its manufacturer certificate is missing or unreadable.'
    say 'The installer can check the TPM manufacturer and help retrieve its certificate.'
    require_tools tpm2_getcap tpm2_createek tpm2_getekcertificate tpm2_flushcontext
    tpm2_getcap -T device:/dev/tpmrm0 properties-fixed >"$tmp/tpm-properties" 2>"$tmp/tpm-tools-error" \
        || die 'Cannot read TPM properties. Check access with: tpm2_getcap -T device:/dev/tpmrm0 properties-fixed'
    manufacturer=$(python3 - "$tmp/tpm-properties" <<'PY'
import pathlib, re, sys
properties = pathlib.Path(sys.argv[1]).read_text()
match = re.search(r'(?m)^TPM2_PT_MANUFACTURER:[ \t]*\n[ \t]+raw:[ \t]*(0x[0-9a-fA-F]+)[ \t]*$', properties)
vendor = int(match[1], 16) if match else None
print({0x414d4400: 'AMD', 0x494e5443: 'Intel'}.get(vendor, 'other'))
PY
) || die 'Cannot identify the TPM manufacturer.'
    case "$manufacturer" in
        AMD) certificate_host=ftpm.amd.com ;;
        Intel) certificate_host=ekop.intel.com ;;
        *) die 'Automatic certificate retrieval is supported for AMD and Intel TPMs. Obtain a manufacturer DER EK certificate and rerun with MYSYNC_EK_CERT=/path/to/ek.der. Identify this TPM with: tpm2_getcap -T device:/dev/tpmrm0 properties-fixed' ;;
    esac
    say "TPM manufacturer: $manufacturer"
    say "The certificate can be requested from $certificate_host over verified HTTPS."
    say "This sends an identifier derived from this TPM's public key to $manufacturer."
    [ -t 1 ] && [ -r /dev/tty ] && [ -w /dev/tty ] \
        || die 'Rerun this installer in a terminal to retrieve the certificate, or supply MYSYNC_EK_CERT=/path/to/manufacturer-ek.der.'
    printf 'Download and save this PC\047s TPM certificate from %s? [y/N] ' "$manufacturer" >/dev/tty
    answer=
    IFS= read -r answer </dev/tty || true
    case "$answer" in
        y|Y|yes|YES) ;;
        *) die 'Certificate download declined. Supply MYSYNC_EK_CERT=/path/to/manufacturer-ek.der to continue.' ;;
    esac
    say "Retrieving the $manufacturer TPM certificate (trying RSA-2048, then P-256 if needed)..."
    # tpm2-tools selects the manufacturer's HTTPS service. TLS verification stays
    # enabled; the signed client independently checks the certificate and TPM key.
    if ! python3 - "$tmp" <<'PY'
import pathlib, resource, shutil, subprocess, sys

directory = pathlib.Path(sys.argv[1])
tcti = ['-T', 'device:/dev/tpmrm0']
def limit_download():
    resource.setrlimit(resource.RLIMIT_FSIZE, (16384, 16384))
    resource.setrlimit(resource.RLIMIT_AS, (256 * 1024 * 1024, 256 * 1024 * 1024))

with (directory / 'ek-recovery.log').open('wb') as log:
    for algorithm in ('rsa', 'ecc'):
        public = directory / f'ek-{algorithm}.pub'
        certificate = directory / f'ek-{algorithm}.der'
        try:
            subprocess.run(['tpm2_createek', *tcti, '-G', algorithm, '-u', str(public), '-c', str(directory / f'ek-{algorithm}.ctx')], check=True, timeout=30, stdout=log, stderr=log)
            subprocess.run(['tpm2_getekcertificate', *tcti, '-u', str(public), '-o', str(certificate)], check=True, timeout=60, preexec_fn=limit_download, stdout=log, stderr=log)
            if not certificate.is_file() or not 0 < certificate.stat().st_size <= 16384:
                continue
            subprocess.run([str(directory / 'mysync'), 'doctor', '--ek-cert', str(certificate)], check=True, timeout=30, stdout=log, stderr=log)
        except (OSError, subprocess.SubprocessError):
            continue
        finally:
            # Flush only the transient object we created. Never use -t/-s/-l,
            # which would flush other applications' keys or sessions.
            context = directory / f'ek-{algorithm}.ctx'
            if context.is_file():
                subprocess.run(['tpm2_flushcontext', *tcti, str(context)], timeout=10, stdout=log, stderr=log, check=False)
        shutil.copyfile(certificate, directory / 'recovered-ek.der')
        sys.exit(0)
sys.exit(1)
PY
    then
        die "Could not retrieve a certificate matching this TPM. Check network access to $certificate_host and your TPM firmware, or supply a manufacturer DER certificate with MYSYNC_EK_CERT=/path/to/ek.der. The client was not installed."
    fi
    if ! python3 - "$tmp/recovered-ek.der" "$ek_cache" <<'PY'
import os, pathlib, stat, sys, tempfile

source, destination = map(pathlib.Path, sys.argv[1:])
parent = destination.parent
if parent.is_symlink():
    raise SystemExit(f'Refusing symbolic-link certificate directory: {parent}')
parent.mkdir(mode=0o700, parents=True, exist_ok=True)
info = parent.lstat()
if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o022:
    raise SystemExit(f'Unsafe certificate directory: {parent}')
if destination.exists() or destination.is_symlink():
    info = destination.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid():
        raise SystemExit(f'Refusing unsafe certificate file: {destination}')
descriptor, staged = tempfile.mkstemp(prefix='.ek-', dir=parent)
try:
    with os.fdopen(descriptor, 'wb') as output:
        output.write(source.read_bytes())
        output.flush()
        os.fsync(output.fileno())
    os.replace(staged, destination)
finally:
    if os.path.exists(staged):
        os.unlink(staged)
PY
    then
        die 'Cannot safely save the verified TPM certificate.'
    fi
    MYSYNC_EK_CERT=$ek_cache
    ok "TPM certificate matches this PC and was saved at $MYSYNC_EK_CERT"
}

step 4 'Checking TPM 2.0 and EK certificate'
ek_cache="${XDG_CONFIG_HOME:-$HOME/.config}/mysync/ek.der"
if [ -n "${MYSYNC_EK_CERT:-}" ]; then
    [ -r "$MYSYNC_EK_CERT" ] || die 'MYSYNC_EK_CERT is not readable by this user.'
    "$tmp/mysync" doctor --ek-cert "$MYSYNC_EK_CERT" || die 'TPM preflight failed; check the diagnostic above for TPM access or an EK certificate mismatch.'
elif [ -e "$ek_cache" ] || [ -L "$ek_cache" ]; then
    [ ! -L "$ek_cache" ] && [ -f "$ek_cache" ] || die "Refusing unsafe saved TPM certificate: $ek_cache"
    if "$tmp/mysync" doctor --ek-cert "$ek_cache" >"$tmp/tpm-check" 2>&1; then
        MYSYNC_EK_CERT=$ek_cache
        ok 'Saved TPM certificate verified.'
    else
        warn 'The saved TPM certificate could not be verified; it will only be replaced after a successful retrieval.'
        recover_ek_certificate
    fi
elif "$tmp/mysync" doctor >"$tmp/tpm-check" 2>&1; then
    cat "$tmp/tpm-check"
elif grep -Fq 'no readable RSA-2048 or P-256 EK certificate was found' "$tmp/tpm-check"; then
    recover_ek_certificate
else
    cat "$tmp/tpm-check" >&2
    die 'TPM preflight failed. Check TPM access and firmware settings using the diagnostic above, then rerun this installer.'
fi

step 5 'Installing client and background service'
destination_dir="$HOME/.local/bin"
unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
for directory in "$destination_dir" "$unit_dir"; do
    [ ! -L "$directory" ] || die "Refusing symbolic-link installation directory: $directory"
    if [ ! -e "$directory" ]; then
        install -d -m 755 "$directory" || die "Cannot create $directory"
    fi
    python3 - "$directory" <<'PY' || exit 1
import os, pathlib, stat, sys
directory = pathlib.Path(sys.argv[1])
info = directory.lstat()
if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o022:
    raise SystemExit(f'Unsafe installation directory: {directory}')
PY
done

command -v flock >/dev/null 2>&1 || die 'The flock utility is required to serialize client installation and updates.'
update_lock="$destination_dir/.mysync-update.lock"
[ ! -L "$update_lock" ] || die "Refusing symbolic-link client update lock: $update_lock"
exec 9>"$update_lock" || die "Cannot open client update lock: $update_lock"
chmod 600 "$update_lock" || die "Cannot protect client update lock: $update_lock"
flock -x 9 || die 'Cannot acquire the client update lock.'
destination="$destination_dir/mysync"
if [ -L "$destination" ]; then
    die "Refusing symbolic-link client binary: $destination"
fi
if [ -e "$destination" ]; then
    [ -f "$destination" ] && [ -x "$destination" ] || die "Existing client is not a regular executable: $destination"
    if ! cmp -s "$tmp/mysync" "$destination"; then
        existing_version=$("$destination" --version 2>/dev/null || true)
        version_relation=$(python3 - "$existing_version" "$version" <<'PY'
import re, sys

installed = re.fullmatch(r'mysync ([0-9]+)\.([0-9]+)\.([0-9]+)', sys.argv[1])
signed = re.fullmatch(r'([0-9]+)\.([0-9]+)\.([0-9]+)', sys.argv[2])
if installed is None or signed is None:
    print('unknown')
else:
    old = tuple(map(int, installed.groups()))
    new = tuple(map(int, signed.groups()))
    print('newer' if old > new else 'replaceable')
PY
)
        case "$version_relation" in
            newer) die "The installed client is newer than signed release $version; refusing to downgrade it." ;;
            replaceable) ;;
            *) die 'Cannot compare the installed client version with the signed release; leave the existing client untouched.' ;;
        esac
        [ -t 1 ] && [ -r /dev/tty ] && [ -w /dev/tty ] || die "The installed client differs from signed release $version. Back up $destination manually, move it aside, then rerun this installer in a terminal."
        printf 'Back up the existing client and install signed MySyncFiles %s? [y/N] ' "$version" >/dev/tty
        answer=
        IFS= read -r answer </dev/tty || true
        case "$answer" in
            y|Y|yes|YES) ;;
            *) die 'The existing client was left untouched.' ;;
        esac
        staged="$destination_dir/.mysync-install-$$"
        [ ! -e "$staged" ] && [ ! -L "$staged" ] || die 'Temporary installation path already exists.'
        install -m 755 "$tmp/mysync" "$staged" || die 'Cannot stage the signed client.'
        backup_dir=$(mktemp -d "$destination.backup.XXXXXXXX") || die 'Cannot create a private backup directory.'
        ln "$destination" "$backup_dir/mysync" || die 'Cannot preserve the existing client; nothing was replaced.'
        mv -f -T -- "$staged" "$destination" || die 'Cannot replace the existing client; its backup was retained.'
        staged=
        ok "Installed signed client at $destination"
        say "Previous client retained at $backup_dir/mysync"
    else
        ok "Signed client is already installed at $destination"
    fi
else
    staged="$destination_dir/.mysync-install-$$"
    [ ! -e "$staged" ] && [ ! -L "$staged" ] || die 'Temporary installation path already exists.'
    install -m 755 "$tmp/mysync" "$staged"
    ln "$staged" "$destination" || die 'The client appeared during installation; it was not replaced.'
    rm -f -- "$staged"
    staged=
    ok "Installed $destination"
fi

cat > "$tmp/mysync.service" <<'MYSYNC_UNIT'
[Unit]
Description=MySyncFiles client
StartLimitIntervalSec=0

[Service]
Type=simple
ExecStart=%h/.local/bin/mysync daemon --all
Restart=always
RestartSec=5
UMask=0077
NoNewPrivileges=true

[Install]
WantedBy=default.target
MYSYNC_UNIT
unit="$unit_dir/mysync.service"
service_ready=1
if [ -L "$unit" ]; then
    die "Refusing symbolic-link service file: $unit"
fi
if [ -e "$unit" ]; then
    if ! cmp -s "$tmp/mysync.service" "$unit"; then
        warn "Existing service file was left untouched: $unit"
        service_ready=0
    fi
else
    install -m 644 "$tmp/mysync.service" "$unit"
    ok 'Installed systemd user service (not started yet).'
fi
say

legacy_profile=0
if [ -e "$config_file" ] || [ -L "$config_file" ]; then
    legacy_profile=$(python3 - "$config_file" <<'PY'
import json, os, pathlib, stat, sys

path = pathlib.Path(sys.argv[1])
info = path.lstat()
if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid():
    raise SystemExit('Existing client profile must be a regular file owned by this user.')
with path.open('rb') as source:
    profile = json.load(source)
if not isinstance(profile, dict):
    raise SystemExit('Existing client profile is not a JSON object.')
if 'token' in profile and profile.get('identity') is not None:
    raise SystemExit('Client profile mixes a legacy token with a TPM identity; review it manually.')
print('1' if 'token' in profile else '0')
PY
) || die 'Cannot inspect the existing client profile; it was left untouched.'
fi
if [ "$legacy_profile" = 1 ]; then
    [ ! -L "$config_dir" ] || die "Refusing symbolic-link client config directory: $config_dir"
    for file in "$config_file" "${config_file%.json}.state.json" "${config_file%.json}.state.journal"; do
        if [ -e "$file" ] || [ -L "$file" ]; then
            [ ! -L "$file" ] && [ -f "$file" ] || die "Refusing non-regular legacy client file: $file"
        fi
    done
    for file in "${config_file%.json}.pairing.json" "${config_file%.json}.enrollment.json"; do
        [ ! -e "$file" ] && [ ! -L "$file" ] || die "A TPM pairing is already pending; review $file before replacing the legacy profile."
    done
    if systemctl --user is-active --quiet mysync.service; then
        die 'Stop the running mysync user service before archiving its legacy profile: systemctl --user stop mysync.service'
    fi
    [ -t 1 ] && [ -r /dev/tty ] && [ -w /dev/tty ] || die 'A legacy token profile was found. Rerun this installer in a terminal to archive it before TPM pairing.'
    warn 'A legacy token profile cannot be used for TPM pairing.'
    say 'The old profile and local revision state can be moved to a private backup; the sync folder stays in place.'
    say 'Back up important files in the sync folder before continuing with the first synchronization.'
    printf 'Archive the legacy profile and continue with TPM pairing? [y/N] ' >/dev/tty
    answer=
    IFS= read -r answer </dev/tty || true
    case "$answer" in
        y|Y|yes|YES) ;;
        *) die 'The legacy profile and local revision state were left untouched.' ;;
    esac
    profile_backup=$(mktemp -d "$config_dir/legacy-profile.XXXXXXXX") || die 'Cannot create a private legacy profile backup.'
    for file in "${config_file%.json}.state.json" "${config_file%.json}.state.journal" "$config_file"; do
        if [ -e "$file" ]; then
            mv -T -- "$file" "$profile_backup/${file##*/}" || die "Could not archive $file; inspect $profile_backup before retrying."
        fi
    done
    ok "Legacy profile and state saved in $profile_backup"
    say 'Choose the existing sync folder at the next prompt.'
fi

prompt_web_permissions=0
if [ "$supports_web_permissions" = 1 ] && [ -z "$web_status" ] && [ -z "$web_permissions" ]; then
    # New installations offer all permissions. Reinstallations keep each saved
    # choice, including a custom selection and an interrupted pairing.
    web_permissions=$(python3 - "$config_file" "${config_file%.json}.pairing.json" <<'PY'
import json, pathlib, sys

choice = 'true'
for filename in sys.argv[1:]:
    path = pathlib.Path(filename)
    if not path.exists():
        continue
    profile = json.loads(path.read_bytes())
    enabled = profile.get('web_permissions_enabled')
    if enabled is not None and type(enabled) is not bool:
        raise SystemExit('Saved web_permissions_enabled must be a boolean.')
    permissions = [profile.get('web_status_enabled', True if enabled is None else enabled)]
    permissions += [profile.get(key, False if enabled is None else enabled) for key in (
        'web_files_enabled', 'web_uploads_enabled', 'web_management_enabled',
        'web_edit_enabled', 'web_run_enabled')]
    if any(type(value) is not bool for value in permissions):
        raise SystemExit('Saved browser permissions must be booleans.')
    choice = 'true' if all(permissions) else 'false' if not any(permissions) else 'custom'
    break
print(choice)
PY
) || die 'Cannot read the saved browser permissions.'
    prompt_web_permissions=1
fi

if [ -t 1 ] && [ -r /dev/tty ]; then
    step 6 'Pairing this client with the server'
    printf 'Folder to synchronize [%s/Sync/%s]: ' "$HOME" "$profile" >/dev/tty
    mirror_dir=
    IFS= read -r mirror_dir </dev/tty || die 'Cannot read the folder from the terminal.'
    [ -n "$mirror_dir" ] || mirror_dir="$HOME/Sync/$profile"
    if [ "$prompt_web_permissions" = 1 ]; then
        case "$web_permissions" in
            true) prompt='Y/n' ;;
            false) prompt='y/N' ;;
            custom) prompt='y/n, Enter to keep saved permissions' ;;
        esac
        while :; do
            printf 'Allow all browser permissions (status, files, uploads, rename/delete, editing and local code execution)? [%s] ' "$prompt" >/dev/tty
            answer=
            IFS= read -r answer </dev/tty || die 'Cannot read the browser permissions choice from the terminal.'
            case "$answer" in
                '') break ;;
                y|Y|yes|YES|o|O|oui|OUI) web_permissions=true; break ;;
                n|N|no|NO|non|NON) web_permissions=false; break ;;
                *) say 'Please answer yes or no.' ;;
            esac
        done
    fi
    set -- setup --server "$SERVER_URL" --dir "$mirror_dir" --config "$config_file"
    if [ -n "$web_permissions" ]; then
        [ "$web_permissions" = custom ] || set -- "$@" --web-permissions "$web_permissions"
    elif [ "$supports_web_status" = 1 ]; then
        if [ -z "$web_status" ]; then
            # Preserve a saved choice, including a setup interrupted before approval.
            web_status=$(python3 - "$config_file" "${config_file%.json}.pairing.json" <<'PY'
import json, pathlib, sys

enabled = True
for filename in sys.argv[1:]:
    path = pathlib.Path(filename)
    if path.exists():
        profile = json.loads(path.read_bytes())
        enabled = profile.get('web_status_enabled', True)
        if type(enabled) is not bool:
            raise SystemExit('Saved web_status_enabled must be a boolean.')
        break
print('true' if enabled else 'false')
PY
) || die 'Cannot read the saved browser status setting.'
            if [ "$web_status" = true ]; then prompt='Y/n'; else prompt='y/N'; fi
            while :; do
                printf 'Enable browser status on this PC? [%s] ' "$prompt" >/dev/tty
                answer=
                IFS= read -r answer </dev/tty || die 'Cannot read the browser status choice from the terminal.'
                case "$answer" in
                    '') break ;;
                    y|Y|yes|YES) web_status=true; break ;;
                    n|N|no|NO) web_status=false; break ;;
                    *) say 'Please answer yes or no.' ;;
                esac
            done
        fi
        set -- "$@" --web-status "$web_status"
    fi
    [ -z "${MYSYNC_SERVER_PUBLIC_KEY:-}" ] || set -- "$@" --server-public-key "$MYSYNC_SERVER_PUBLIC_KEY"
    [ -z "${MYSYNC_EK_CERT:-}" ] || set -- "$@" --ek-cert "$MYSYNC_EK_CERT"
    if [ -n "${MYSYNC_EK_CHAIN:-}" ]; then
        [ -r "$MYSYNC_EK_CHAIN" ] || die 'MYSYNC_EK_CHAIN is not readable by this user.'
        set -- "$@" --ek-chain "$MYSYNC_EK_CHAIN"
    fi
    "$destination" "$@" </dev/tty || die 'Pairing or first synchronization is incomplete. Rerun this installer or mysync setup to resume; the service remains stopped.'
    if [ "$service_ready" = 1 ]; then
        systemctl --user daemon-reload || die 'Synchronization succeeded, but the user service manager could not reload. Retry: systemctl --user daemon-reload && systemctl --user restart mysync.service'
        systemctl --user enable mysync.service || die 'Synchronization succeeded, but the user service could not be enabled.'
        systemctl --user restart mysync.service || die 'Synchronization succeeded, but the user service could not start. Retry: systemctl --user restart mysync.service; inspect: systemctl --user status mysync.service'
        ok 'Client paired, files checked and user service started.'
    else
        warn 'Pairing succeeded, but the existing service file differs; review it before starting the service.'
        say 'After reviewing the unit: systemctl --user daemon-reload && systemctl --user restart mysync.service'
    fi
    say 'For startup without login: sudo loginctl enable-linger "$(id -un)"'
else
    set -- "$destination" setup --config "$config_file" --server "$SERVER_URL" --dir "$HOME/Sync"
    if [ -n "$web_permissions" ] && [ "$web_permissions" != custom ]; then
        set -- "$@" --web-permissions "$web_permissions"
    fi
    [ -z "$web_status" ] || set -- "$@" --web-status "$web_status"
    [ -z "${MYSYNC_EK_CERT:-}" ] || set -- "$@" --ek-cert "$MYSYNC_EK_CERT"
    [ -z "${MYSYNC_EK_CHAIN:-}" ] || set -- "$@" --ek-chain "$MYSYNC_EK_CHAIN"
    [ -z "${MYSYNC_SERVER_PUBLIC_KEY:-}" ] || set -- "$@" --server-public-key "$MYSYNC_SERVER_PUBLIC_KEY"
    next_command=$(python3 - "$@" <<'PY'
import shlex, sys
print(shlex.join(sys.argv[1:]))
PY
) || die 'Cannot prepare the setup command.'
    say "Next: run $next_command in a terminal."
    say 'The user service remains stopped until setup succeeds.'
fi
