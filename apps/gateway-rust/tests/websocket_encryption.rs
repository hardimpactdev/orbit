use std::io::Write;
use std::process::{Command, Stdio};

use laravel::crypt::{Cipher, Encrypter};

#[test]
#[ignore = "requires PHP and the Gateway Composer dependencies"]
fn php_decrypts_websocket_credentials() {
    // The production admission code can borrow an Encrypter without knowing
    // how the Gateway loads its key.
    const KEY: &[u8; 32] = b"fixture-key-for-websocket-tests!";
    const SECRET: &str = "websocket-credential-for-the-round-trip";
    let autoload =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../gateway/vendor/autoload.php");

    for (cipher, php_cipher) in [
        (Cipher::Aes256Cbc, "aes-256-cbc"),
        (Cipher::Aes256Gcm, "aes-256-gcm"),
    ] {
        let encrypter = Encrypter::new(KEY, cipher).expect("fixture key is valid");
        let ciphertext = encrypter.encrypt_string(SECRET).expect("encrypt fixture");
        let mut php = Command::new("php")
            .args([
                "-r",
                r#"
require $argv[1];
[$key, $ciphertext] = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
$encrypter = new Illuminate\Encryption\Encrypter($key, $argv[2]);
echo $encrypter->decryptString($ciphertext);
"#,
            ])
            .arg(&autoload)
            .arg(php_cipher)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start PHP");
        php.stdin
            .take()
            .expect("PHP stdin")
            .write_all(
                &serde_json::to_vec(&(std::str::from_utf8(KEY).unwrap(), ciphertext)).unwrap(),
            )
            .expect("send fixture to PHP");
        let output = php.wait_with_output().expect("wait for PHP");
        assert!(
            output.status.success(),
            "PHP decryption failed for {php_cipher}"
        );
        assert_eq!(output.stdout, SECRET.as_bytes(), "{php_cipher}");
    }
}
