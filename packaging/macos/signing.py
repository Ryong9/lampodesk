"""Local code signing. Setup is explicit so losing the key cannot silently change identity."""
from contextlib import contextmanager
from pathlib import Path
import re
import secrets
import shlex
import subprocess
import tempfile

SECURITY = "/usr/bin/security"
CODESIGN = "/usr/bin/codesign"
OPENSSL = "/usr/bin/openssl"
KEYCHAIN = Path.home() / "Library/Keychains/lampodesk-signing.keychain-db"
NAME = "lampodesk Local Code Signing"
APP_ID = "com.lampodesk.app"
LOGIN = KEYCHAIN.with_name("login.keychain-db")
ITEM = ["-s", APP_ID + ".local-signing", "-a", "lampodesk-signing"]
CERTIFICATE_CONFIG = f"""[req]
distinguished_name = subject
prompt = no
x509_extensions = signing
[subject]
CN = {NAME}
[signing]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
subjectKeyIdentifier = hash
"""


def private_command(*args):
    # security's interactive input also accepts a single piped command. No passwords in argv.
    fields = list(map(str, args))
    if any(any(c in field for c in '\n\r"\\') for field in fields):
        raise SystemExit("Unsupported character in a keychain argument")
    command = " ".join(f'"{field}"' for field in fields)
    subprocess.run([SECURITY, "-i"], input=command + "\n", text=True, check=True,
                   stdout=subprocess.DEVNULL)


def create_identity():
    with tempfile.TemporaryDirectory(prefix="lampodesk-cert-") as directory:
        work = Path(directory)
        config = work / "cert.conf"
        config.write_text(CERTIFICATE_CONFIG)
        password = secrets.token_hex(32)
        # Even the temporary key and PKCS#12 archive are encrypted.
        subprocess.run([OPENSSL, "req", "-newkey", "rsa:3072", "-x509", "-days", "7300",
                        "-sha256", "-config", config, "-keyout", "key.pem", "-out", "cert.pem",
                        "-passout", "stdin"], cwd=work, input=password + "\n", text=True, check=True)
        subprocess.run([OPENSSL, "pkcs12", "-export", "-in", "cert.pem", "-inkey", "key.pem",
                        "-out", "signing.p12", "-passin", "stdin", "-passout", "stdin"],
                       cwd=work, input=(password + "\n") * 2, text=True, check=True)
        private_command("import", work / "signing.p12", "-k", KEYCHAIN, "-x", "-P",
                        password, "-T", CODESIGN)


def fingerprint():
    identities = subprocess.check_output([SECURITY, "find-identity", "-p", "codesigning", KEYCHAIN], text=True)
    matches = set(re.findall(r'([0-9A-Fa-f]{40}) "' + re.escape(NAME) + '"', identities))
    if len(matches) != 1:
        raise SystemExit(f"Expected one {NAME} identity in {KEYCHAIN}. Restore the original keychain.")
    return matches.pop()


def targets(app):
    for role in ("agent", "viewer"):
        yield app / "Contents" / "MacOS" / f"lampodesk-{role}", f"com.lampodesk.{role}"
    yield app, APP_ID


def requirement(identifier, identity):
    return f'identifier "{identifier}" and certificate leaf = H"{identity}"'


def sign(app):
    with unlocked() as identity:
        # Sign nested programs first. The outer signature seals them and the resources.
        for path, identifier in targets(app):
            subprocess.run([CODESIGN, "--force", "--keychain", KEYCHAIN, "--sign", identity,
                            "--identifier", identifier, "--timestamp=none",
                            "-r=designated => " + requirement(identifier, identity), path], check=True)
        return identity


def verify(app, identity):
    for path, identifier in targets(app):
        subprocess.run([CODESIGN, "--verify", "--strict", "-R=" + requirement(identifier, identity),
                        path], check=True)
    subprocess.run([CODESIGN, "--verify", "--deep", "--strict", "--verbose=2", app], check=True)


SEARCH = [SECURITY, "list-keychains", "-d", "user"]


def search_list():
    return shlex.split(subprocess.check_output(SEARCH, text=True))


def remove_from_search():
    # Remove only this keychain, preserving changes made by other apps during signing.
    paths = search_list()
    others = [path for path in paths if Path(path).resolve() != KEYCHAIN.resolve()]
    if len(others) != len(paths):
        subprocess.run([*SEARCH, "-s", *others], check=True)


def initialize():
    if KEYCHAIN.exists():
        raise SystemExit(f"Refusing to replace {KEYCHAIN}")
    # Never update an existing password. If only the login item survives, recover the
    # dedicated keychain instead of silently issuing a different signing identity.
    password = secrets.token_hex(32)
    private_command("add-generic-password", *ITEM, "-l", NAME, "-w", password, LOGIN)
    private_command("create-keychain", "-p", password, KEYCHAIN)
    try:
        remove_from_search()
        private_command("unlock-keychain", "-p", password, KEYCHAIN)
        create_identity()
        private_command("set-key-partition-list", "-S", "apple-tool:,apple:", "-s",
                        "-k", password, KEYCHAIN)
        print("Created signing identity", fingerprint())
    finally:
        subprocess.run([SECURITY, "lock-keychain", KEYCHAIN], check=True)


@contextmanager
def unlocked():
    if not KEYCHAIN.is_file():
        raise SystemExit(f"Missing {KEYCHAIN}. Run signing.py once on a new Mac or restore your existing keychain.")
    # codesign on macOS 26 also needs the keychain in the search list, even with --keychain.
    paths = search_list()
    add = KEYCHAIN.resolve() not in [Path(path).resolve() for path in paths]
    password = subprocess.check_output(
        [SECURITY, "find-generic-password", *ITEM, "-w", LOGIN], text=True
    ).strip()
    if not re.fullmatch(r"[0-9a-f]{64}", password):
        raise SystemExit("Invalid signing keychain password item")
    private_command("unlock-keychain", "-p", password, KEYCHAIN)
    try:
        if add:
            subprocess.run([*SEARCH, "-s", *paths, KEYCHAIN], check=True)
        yield fingerprint()
    finally:
        try:
            subprocess.run([SECURITY, "lock-keychain", KEYCHAIN], check=True)
        finally:
            if add:
                remove_from_search()


if __name__ == "__main__":
    initialize()
