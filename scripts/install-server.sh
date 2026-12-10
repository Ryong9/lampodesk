#!/usr/bin/env bash
# Interactive server setup for Debian/Ubuntu with systemd.
set -euo pipefail
set +x

die() { printf '설치 중단: %s\n' "$*" >&2; exit 1; }
ask() { read -r -p "$1" answer || die "입력이 끝났습니다."; }
confirm() {
    local default=${2:-N} hint=y/N
    if [[ $default == Y ]]; then hint=Y/n; fi
    while true; do
        ask "$1 [$hint] "
        case "${answer:-$default}" in [yY]|[yY][eE][sS]) return 0 ;; [nN]|[nN][oO]) return 1 ;; esac
    done
}

valid_domain() {
    local label
    [[ ${#1} -le 253 && $1 == *.* && $1 != .* && $1 != *. && $1 != *..* ]] || return 1
    local IFS=.
    local -a labels
    read -ra labels <<< "$1"
    for label in "${labels[@]}"; do
        [[ $label =~ ^[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?$ ]] || return 1
    done
    [[ ! $1 =~ ^[0-9.]+$ ]]
}

unit_file() {
    local name=$1 args=$2 file="/etc/systemd/system/lampodesk-$1.service"
    if systemctl cat "lampodesk-$name.service" >/dev/null 2>&1 || sudo test -e "$file"; then
        printf '기존 서비스 사용: %s\n' "$name"
        return
    fi
    cat > "$scratch/unit" <<UNIT
[Unit]
Description=lampodesk $name server
After=network-online.target
Wants=network-online.target

[Service]
User=lampodesk
Group=$service_group
ExecStart=$bin/lampodesk-$name $args
Restart=on-failure
RestartSec=2
UMask=0077
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=$data

[Install]
WantedBy=multi-user.target
UNIT
    sudo install -m 0644 "$scratch/unit" "$file"
}

configure_caddy() {
    local file marker="# lampodesk: $domain"
    file=$(sudo realpath -e /etc/caddy/Caddyfile) || die 'Caddyfile 경로를 확인하세요.'
    if ! sudo grep -Fxq "$marker" "$file"; then
        caddy_candidate=$(sudo mktemp "$(dirname "$file")/.lampodesk-candidate.XXXXXXXX")
        caddy_backup=$(sudo mktemp "$(dirname "$file")/.lampodesk-backup.XXXXXXXX")
        sudo cp --preserve=mode,ownership "$file" "$caddy_backup"
        sudo cp --preserve=mode,ownership "$caddy_backup" "$caddy_candidate"
        printf '\n%s\n%s {\n    reverse_proxy 127.0.0.1:8443\n}\n' "$marker" "$domain" > "$scratch/site"
        sudo tee -a "$caddy_candidate" < "$scratch/site" >/dev/null
        sudo caddy validate --config "$caddy_candidate" --adapter caddyfile
        sudo cmp -s "$file" "$caddy_backup" || die 'Caddyfile이 변경됐습니다. 다시 실행하세요.'
        sudo mv -f "$caddy_candidate" "$file"
    else
        sudo caddy validate --config "$file" --adapter caddyfile
    fi
    if ! sudo systemctl enable --now caddy || ! sudo systemctl reload caddy; then
        if [[ -n $caddy_backup ]]; then sudo mv -f "$caddy_backup" "$file"; fi
        die 'Caddy 시작 또는 적용 실패. sudo journalctl -u caddy 로 확인하세요.'
    fi
}

if [[ ${1:-} == --help || ${1:-} == -h ]]; then
    echo "사용법: bash scripts/install-server.sh   (Ubuntu/Debian, systemd, 일반 사용자 + sudo)"
    echo "시그널링·중계 서버 선택 → 주소 및 HTTPS 설정 → 계획 확인 → 빌드와 서비스 시작"
    exit 0
fi
[[ $# == 0 ]] || die "--help로 사용법을 확인하세요."
[[ $(uname -s) == Linux && -d /run/systemd/system && -f /etc/debian_version ]] ||
    die "Ubuntu/Debian 계열의 systemd Linux에서 실행하세요."
(( EUID != 0 )) || die "sudo 없이 실행하세요. 필요한 단계에서 sudo를 요청합니다."
for cmd in sudo systemctl apt-get python3; do command -v "$cmd" >/dev/null || die "$cmd 명령이 필요합니다."; done
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
[[ -f $repo/crates/relay/Cargo.toml ]] || die "relay-server 브랜치의 저장소에서 실행하세요."
bin=/usr/local/bin
data=/var/lib/lampodesk
keys=$data/keys.json
config=$data/relay.toml

printf '%s\n' '1) 시그널링 + 중계 (집 서버 권장)' '2) 시그널링만' '3) 중계만'
while true; do
    ask '설치할 서비스 [1]: '
    case "${answer:-1}" in
        1) components=(signal relay); break ;;
        2) components=(signal); break ;;
        3) components=(relay); break ;;
    esac
done
sudo -v
domain='' public_ip='' proxy=false link=false relay_account=lampodesk new_keys=false
if [[ ${components[0]} == signal ]]; then
    if sudo test -f "$keys"; then
        # Extract only the public address from the existing key file.
        url=$(sudo -u lampodesk python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["public_url"])' "$keys")
        domain=${url#wss://}
        printf '기존 시그널링 주소와 키를 사용합니다: %s\n' "$url"
    else
        new_keys=true
        while true; do
            ask '시그널링 도메인 (예: signal.example.com): '
            if valid_domain "$answer"; then domain=$answer; break; fi
            echo '도메인 이름만 입력하세요.'
        done
    fi
    if valid_domain "$domain" && confirm '이 서버에서 Caddy로 HTTPS를 구성할까요? 기존 프록시가 있으면 N을 선택하세요.' Y; then
        proxy=true
    fi
fi
if [[ ${components[*]} == *relay* ]]; then
    if sudo test -f "$config"; then
        echo "기존 중계 주소와 계정을 사용합니다: $config"
    else
        while true; do
            ask '집 공유기 WAN의 공인 IPv4 주소: '
            if python3 -c 'import ipaddress,sys; a=ipaddress.IPv4Address(sys.argv[1]); sys.exit(not (a.is_global and not a.is_multicast))' "$answer" 2>/dev/null; then
                public_ip=$answer; break
            fi
            echo '인터넷에서 접근 가능한 공인 IPv4 숫자 주소가 필요합니다.'
        done
    fi
    if [[ ${#components[@]} == 2 ]]; then
        link_default=N
        if $new_keys; then link_default=Y; fi
        if confirm '앞으로 발급할 연결 코드에 이 서버의 중계 계정을 등록할까요?' "$link_default"; then
            link=true
            if sudo test -f "$config"; then
                ask '기존 중계 계정 이름 [lampodesk]: '
                relay_account=${answer:-lampodesk}
            fi
        fi
    fi
fi

printf '\n설치할 서비스: %s\n' "${components[*]}"
[[ -z $domain ]] || echo "시그널링 주소: $domain"
[[ -z $public_ip ]] || echo "중계 공인 주소: $public_ip"
if $proxy; then echo "HTTPS: Caddy 설치 및 $domain 프록시 적용"; fi
if $link; then echo '연결 코드: 로컬 중계 계정 등록 (기존 중계 지정값이 있으면 교체)'; fi
echo "빌드 도구 설치, 실행 파일 교체 및 선택한 서비스 시작/재시작. 기존 키·계정·서비스 파일은 보존합니다."
confirm '적용할까요?' || { echo '취소했습니다.'; exit 0; }

scratch=$(mktemp -d)
caddy_candidate='' caddy_backup=''
cleanup() {
    rm -rf -- "$scratch"
    if [[ -n $caddy_candidate ]]; then sudo rm -f -- "$caddy_candidate"; fi
    if [[ -n $caddy_backup ]]; then sudo rm -f -- "$caddy_backup"; fi
}
trap cleanup EXIT
packages=(build-essential cmake pkg-config curl ca-certificates)
if $proxy && ! command -v caddy >/dev/null; then packages+=(caddy); fi
sudo apt-get update
sudo apt-get install -y "${packages[@]}"
if [[ -f $HOME/.cargo/env ]]; then source "$HOME/.cargo/env"; fi
if ! command -v cargo >/dev/null; then
    curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs -o "$scratch/rustup-init.sh"
    sh "$scratch/rustup-init.sh" -y --profile minimal --no-modify-path
    source "$HOME/.cargo/env"
fi
build_args=()
for name in "${components[@]}"; do build_args+=(-p "lampodesk-$name"); done
cd "$repo"
cargo build --locked --release --target-dir "$repo/target" "${build_args[@]}"

if ! id lampodesk >/dev/null 2>&1; then
    sudo useradd --system --user-group --home-dir "$data" --shell /usr/sbin/nologin lampodesk
fi
service_group=$(id -gn lampodesk)
sudo install -d -m 0700 -o lampodesk -g "$service_group" "$data"
if [[ ! -d $bin ]]; then sudo install -d "$bin"; fi
for name in "${components[@]}"; do
    sudo install -m 0755 "$repo/target/release/lampodesk-$name" "$bin/lampodesk-$name"
done
as_service=(sudo -u lampodesk)
signal=("${as_service[@]}" "$bin/lampodesk-signal")
relay=("${as_service[@]}" "$bin/lampodesk-relay" --config "$config")
for name in "${components[@]}"; do
    case "$name" in
        signal)
            if ! sudo test -f "$keys"; then
                "${signal[@]}" init --file "$keys" --public-url "wss://$domain" --mode per-device
            fi
            unit_file signal "--keys $keys --state $data/state.json"
            ;;
        relay)
            if ! sudo test -f "$config"; then
                "${relay[@]}" init --public-ip "$public_ip" >/dev/null
            fi
            "${relay[@]}" check
            unit_file relay "--config $config"
            ;;
    esac
done
if $link; then
    # Keep the credentials inside a single service-account pipe, even when sudo uses a PTY.
    "${as_service[@]}" bash -o pipefail -c '
        "$1/lampodesk-relay" --config "$2" connection-line --account "$4" |
            "$1/lampodesk-signal" relay --file "$3" set
    ' bash "$bin" "$config" "$keys" "$relay_account"
fi
sudo systemctl daemon-reload
for name in "${components[@]}"; do
    sudo systemctl enable "lampodesk-$name.service"
    sudo systemctl restart "lampodesk-$name.service"
    systemctl is-active --quiet "lampodesk-$name.service" || die "서비스 로그 확인: sudo journalctl -u lampodesk-$name"
done
if $proxy; then configure_caddy; fi

printf '\n%s\n' '서버 설치를 마쳤습니다. 다음은 공유기와 앱에서 확인하세요.'
if [[ ${components[0]} == signal ]]; then
    if $proxy; then
        echo "DNS A 레코드 $domain → 집 공인 IPv4. 공유기의 TCP 80·443 → 이 Linux PC."
    else
        echo '기존 HTTPS 프록시에서 시그널링 도메인을 127.0.0.1:8443으로 연결하세요.'
    fi
    echo '8443과 관리용 8444는 공유기에서 열지 않습니다.'
    echo "PC마다 연결 코드 발급: sudo -u lampodesk $bin/lampodesk-signal key --file $keys add '기기 이름'"
    echo "호스트·뷰어 공개키 등록: $keys.devices.json (docs/device-viewer-policy.md)"
fi
if [[ ${components[*]} == *relay* ]]; then
    echo "공유기와 Linux 방화벽에서 relay.toml의 UDP 포트를 허용하세요. 기본값은 3478과 49152~65535입니다."
    if ! $link; then
        echo "중계 등록이 필요하면 $bin/lampodesk-relay --config $config connection-line 을 서버 계정으로 실행하고"
        echo '출력을 시그널링 서버의 relay set 입력란에 붙여 넣으세요. 이 줄에는 중계 비밀번호가 들어 있습니다.'
    fi
fi
echo '한쪽 PC를 휴대폰 테더링에 연결해 집 밖에서 확인하세요. 접속 로그의 relayed는 중계를 거쳤다는 뜻입니다.'
