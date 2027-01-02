/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust RFC 4180 multi-format password CSV importer.
//!
//! Supports Apple Passwords (macOS Sequoia/Tahoe EN & PT-BR exports), Chrome /
//! Brave / Edge / Arc, Bitwarden, 1Password, and Firefox CSV exports.

use std::io::Read;
use std::path::Path;

use zeroize::{Zeroize, Zeroizing};

use crate::{
    PasswordError, PasswordVault, Result, canonicalize_http_origin, is_valid_totp_or_empty,
};

/// Maximum CSV import size (32 MiB) to bound memory allocation on untrusted files.
const MAX_CSV_IMPORT_BYTES: usize = 32 * 1024 * 1024;
/// Maximum warnings stored in [`PasswordImportSummary::warnings`] to prevent unbounded OOM.
const MAX_CSV_WARNINGS: usize = 100;
/// Maximum byte length accepted for a single CSV field (bounds unclosed-quote memory use).
const MAX_CSV_FIELD_BYTES: usize = 256 * 1024;
/// Maximum columns accepted in a single CSV row.
const MAX_CSV_COLUMNS: usize = 256;

/// Summary returned by [`PasswordVault::import_csv_bytes`] and
/// [`PasswordVault::import_csv_file`]. Never contains passwords, usernames,
/// notes, or TOTP secrets.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct PasswordImportSummary {
    pub imported: usize,
    pub updated: usize,
    pub skipped: usize,
    pub totp_imported: usize,
    pub warnings: Vec<String>,
}

/// Column mapping discovered from a CSV header row.
#[derive(Default)]
struct ColumnMap {
    title: Option<usize>,
    url: Option<usize>,
    username: Option<usize>,
    password: Option<usize>,
    notes: Option<usize>,
    totp: Option<usize>,
}

pub(crate) struct ImportedRow {
    pub origin: String,
    pub username: String,
    pub password: String,
    pub title: Option<String>,
    pub notes: Option<String>,
    pub totp_uri: Option<String>,
}

impl Drop for ImportedRow {
    fn drop(&mut self) {
        self.password.zeroize();
        if let Some(ref mut totp) = self.totp_uri {
            totp.zeroize();
        }
        if let Some(ref mut notes) = self.notes {
            notes.zeroize();
        }
    }
}

/// Fold common Latin/Portuguese diacritics and strip separators so header
/// matching is resilient across EN and PT-BR browser/password exports.
fn normalize_header_key(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('\u{feff}');
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        let folded = match ch {
            'á' | 'à' | 'â' | 'ã' | 'ä' | 'Á' | 'À' | 'Â' | 'Ã' | 'Ä' => 'a',
            'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => 'u',
            'ç' | 'Ç' => 'c',
            'ñ' | 'Ñ' => 'n',
            other => other,
        };
        if folded.is_ascii_alphanumeric() {
            out.push(folded.to_ascii_lowercase());
        }
    }
    out
}

fn detect_columns(header: &[String]) -> Result<ColumnMap> {
    let mut map = ColumnMap::default();
    for (idx, raw_col) in header.iter().enumerate() {
        let norm = normalize_header_key(raw_col);
        match norm.as_str() {
            "title" | "titulo" | "name" | "nome" if map.title.is_none() => {
                map.title = Some(idx);
            },
            "url" | "loginuri" | "origin" | "site" | "website" | "uri" | "endereco"
                if map.url.is_none() =>
            {
                map.url = Some(idx);
            },
            "username" | "loginusername" | "nomedeusuario" | "usuario" | "user" | "email"
                if map.username.is_none() =>
            {
                map.username = Some(idx);
            },
            "password" | "loginpassword" | "senha" if map.password.is_none() => {
                map.password = Some(idx);
            },
            "notes" | "note" | "notas" | "observacoes" if map.notes.is_none() => {
                map.notes = Some(idx);
            },
            "otpauth" | "logintotp" | "totp" | "otp" | "2fa" if map.totp.is_none() => {
                map.totp = Some(idx);
            },
            _ => {},
        }
    }

    if map.url.is_none() || map.password.is_none() {
        return Err(PasswordError::Corrupt(
            "unsupported CSV header: missing required URL or password column".to_owned(),
        ));
    }
    Ok(map)
}

enum ParsedRow {
    Row(Vec<String>),
    Malformed,
}

/// Streaming RFC 4180 CSV parser handling quoted fields, escaped `""`,
/// embedded newlines inside quotes, and CRLF/LF/CR line endings.
struct CsvStreamParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> CsvStreamParser<'a> {
    fn new(input: &'a str) -> Self {
        let trimmed = input.strip_prefix('\u{feff}').unwrap_or(input);
        Self {
            bytes: trimmed.as_bytes(),
            pos: 0,
        }
    }

    fn next_record(&mut self) -> Option<ParsedRow> {
        while self.pos < self.bytes.len() {
            let record_start = self.pos;
            let row = self.parse_single_record();
            match row {
                Ok(fields) => {
                    // Skip completely blank lines (e.g. trailing newline at EOF).
                    if fields.len() == 1 && fields[0].is_empty() && self.pos > record_start {
                        continue;
                    }
                    return Some(ParsedRow::Row(fields));
                },
                Err(()) => return Some(ParsedRow::Malformed),
            }
        }
        None
    }

    fn parse_single_record(&mut self) -> std::result::Result<Vec<String>, ()> {
        let mut fields = Vec::new();
        loop {
            let field = match self.parse_single_field() {
                Ok(field) => field,
                Err(()) => {
                    zeroize_string_vec(&mut fields);
                    return Err(());
                },
            };
            if fields.len() >= MAX_CSV_COLUMNS {
                let mut dropped_field = field;
                dropped_field.zeroize();
                zeroize_string_vec(&mut fields);
                self.skip_to_end_of_line();
                return Err(());
            }
            fields.push(field);

            if self.pos >= self.bytes.len() {
                break;
            }
            match self.bytes[self.pos] {
                b',' => {
                    self.pos += 1;
                    // Trailing comma at EOF yields a final empty field.
                    if self.pos >= self.bytes.len() {
                        fields.push(String::new());
                        break;
                    }
                },
                b'\r' => {
                    self.pos += 1;
                    if self.pos < self.bytes.len() && self.bytes[self.pos] == b'\n' {
                        self.pos += 1;
                    }
                    break;
                },
                b'\n' => {
                    self.pos += 1;
                    break;
                },
                _ => {
                    zeroize_string_vec(&mut fields);
                    self.skip_to_end_of_line();
                    return Err(());
                },
            }
        }
        Ok(fields)
    }

    fn parse_single_field(&mut self) -> std::result::Result<String, ()> {
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'"' {
            self.pos += 1;
            let mut out = Vec::new();
            let mut closed = false;
            while self.pos < self.bytes.len() {
                let b = self.bytes[self.pos];
                self.pos += 1;
                if b == b'"' {
                    if self.pos < self.bytes.len() && self.bytes[self.pos] == b'"' {
                        if out.len() >= MAX_CSV_FIELD_BYTES {
                            out.zeroize();
                            self.skip_to_end_of_line();
                            return Err(());
                        }
                        out.push(b'"');
                        self.pos += 1;
                    } else {
                        closed = true;
                        break;
                    }
                } else {
                    if out.len() >= MAX_CSV_FIELD_BYTES {
                        out.zeroize();
                        self.skip_to_end_of_line();
                        return Err(());
                    }
                    out.push(b);
                }
            }
            if !closed {
                out.zeroize();
                return Err(());
            }
            // Allow optional horizontal whitespace after a closing quote before
            // the field delimiter/newline (common in hand-edited CSVs), but
            // reject unexpected trailing content.
            while self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b' ' | b'\t') {
                self.pos += 1;
            }
            if self.pos < self.bytes.len() && !matches!(self.bytes[self.pos], b',' | b'\r' | b'\n')
            {
                out.zeroize();
                self.skip_to_end_of_line();
                return Err(());
            }
            let text = String::from_utf8(out).map_err(|err| {
                let mut bytes = err.into_bytes();
                bytes.zeroize();
            })?;
            Ok(text)
        } else {
            let start = self.pos;
            while self.pos < self.bytes.len() {
                let b = self.bytes[self.pos];
                if matches!(b, b',' | b'\r' | b'\n') {
                    break;
                }
                if self.pos - start >= MAX_CSV_FIELD_BYTES {
                    self.skip_to_end_of_line();
                    return Err(());
                }
                self.pos += 1;
            }
            let slice = &self.bytes[start..self.pos];
            let text = std::str::from_utf8(slice).map_err(|_| ())?.to_owned();
            Ok(text)
        }
    }

    fn skip_to_end_of_line(&mut self) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'\r' {
                if self.pos < self.bytes.len() && self.bytes[self.pos] == b'\n' {
                    self.pos += 1;
                }
                break;
            }
            if b == b'\n' {
                break;
            }
        }
    }
}

enum OriginNormalizeOutcome {
    Origin(String),
    SkipEmpty,
    SkipNonHttp,
    SkipInternal,
    SkipInvalid,
}

fn normalize_csv_url_to_origin(raw_url: &str) -> OriginNormalizeOutcome {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return OriginNormalizeOutcome::SkipEmpty;
    }
    match canonicalize_http_origin(trimmed) {
        crate::OriginParse::Valid(origin) => OriginNormalizeOutcome::Origin(origin),
        crate::OriginParse::Internal => OriginNormalizeOutcome::SkipInternal,
        crate::OriginParse::NonHttp => OriginNormalizeOutcome::SkipNonHttp,
        crate::OriginParse::Invalid => OriginNormalizeOutcome::SkipInvalid,
    }
}

fn zeroize_string_vec(fields: &mut Vec<String>) {
    for field in fields.iter_mut() {
        field.zeroize();
    }
    fields.clear();
}

fn push_warning_capped(
    warnings: &mut Vec<String>,
    omitted_warnings: &mut usize,
    make_msg: impl FnOnce() -> String,
) {
    if warnings.len() < MAX_CSV_WARNINGS {
        warnings.push(make_msg());
    } else {
        *omitted_warnings += 1;
    }
}

fn finalize_capped_warnings(warnings: &mut Vec<String>, omitted_warnings: usize) {
    if omitted_warnings > 0 {
        let omitted_total = if warnings.len() >= MAX_CSV_WARNINGS {
            warnings.pop();
            omitted_warnings + 1
        } else {
            omitted_warnings
        };
        warnings.push(format!("{omitted_total} additional warnings omitted"));
    }
}

fn opt_field(row: &[String], index: Option<usize>) -> Option<String> {
    index
        .and_then(|idx| row.get(idx))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

impl PasswordVault {
    /// Import credentials from raw CSV bytes (Apple Passwords, Chrome/Brave/Edge/Arc,
    /// Bitwarden, 1Password, or Firefox format).
    pub fn import_csv_bytes(&self, csv_bytes: &[u8]) -> Result<PasswordImportSummary> {
        if csv_bytes.len() > MAX_CSV_IMPORT_BYTES {
            return Err(PasswordError::Corrupt(format!(
                "CSV input exceeds maximum allowed size of {MAX_CSV_IMPORT_BYTES} bytes"
            )));
        }
        let text = std::str::from_utf8(csv_bytes)
            .map_err(|_| PasswordError::Corrupt("CSV input is not valid UTF-8".to_owned()))?;

        let mut parser = CsvStreamParser::new(text);
        let Some(first) = parser.next_record() else {
            return Err(PasswordError::Corrupt("CSV input is empty".to_owned()));
        };
        let header = match first {
            ParsedRow::Row(fields) => fields,
            ParsedRow::Malformed => {
                return Err(PasswordError::Corrupt(
                    "CSV header row is malformed".to_owned(),
                ));
            },
        };
        let col_count = header.len();
        let columns = detect_columns(&header)?;
        let url_idx = columns.url.expect("checked in detect_columns");
        let password_idx = columns.password.expect("checked in detect_columns");

        let mut summary = PasswordImportSummary::default();
        let mut omitted_warnings = 0usize;
        let mut rows_to_import: Vec<ImportedRow> = Vec::new();
        let mut row_num = 1usize;

        while let Some(parsed) = parser.next_record() {
            row_num += 1;
            let mut fields = match parsed {
                ParsedRow::Row(fields) => fields,
                ParsedRow::Malformed => {
                    summary.skipped += 1;
                    push_warning_capped(&mut summary.warnings, &mut omitted_warnings, || {
                        format!("row {row_num}: malformed CSV row")
                    });
                    continue;
                },
            };

            if fields.len() > col_count || url_idx >= fields.len() || password_idx >= fields.len() {
                zeroize_string_vec(&mut fields);
                summary.skipped += 1;
                push_warning_capped(&mut summary.warnings, &mut omitted_warnings, || {
                    format!("row {row_num}: unexpected column count")
                });
                continue;
            }

            let origin = match normalize_csv_url_to_origin(&fields[url_idx]) {
                OriginNormalizeOutcome::Origin(origin) => origin,
                OriginNormalizeOutcome::SkipEmpty => {
                    zeroize_string_vec(&mut fields);
                    summary.skipped += 1;
                    push_warning_capped(&mut summary.warnings, &mut omitted_warnings, || {
                        format!("row {row_num}: skipped entry missing URL")
                    });
                    continue;
                },
                OriginNormalizeOutcome::SkipNonHttp => {
                    zeroize_string_vec(&mut fields);
                    summary.skipped += 1;
                    push_warning_capped(&mut summary.warnings, &mut omitted_warnings, || {
                        format!("row {row_num}: skipped non-http(s) URL")
                    });
                    continue;
                },
                OriginNormalizeOutcome::SkipInternal => {
                    zeroize_string_vec(&mut fields);
                    summary.skipped += 1;
                    push_warning_capped(&mut summary.warnings, &mut omitted_warnings, || {
                        format!("row {row_num}: skipped internal origin")
                    });
                    continue;
                },
                OriginNormalizeOutcome::SkipInvalid => {
                    zeroize_string_vec(&mut fields);
                    summary.skipped += 1;
                    push_warning_capped(&mut summary.warnings, &mut omitted_warnings, || {
                        format!("row {row_num}: skipped invalid URL")
                    });
                    continue;
                },
            };

            let password = std::mem::take(&mut fields[password_idx]);
            if password.is_empty() {
                zeroize_string_vec(&mut fields);
                summary.skipped += 1;
                push_warning_capped(&mut summary.warnings, &mut omitted_warnings, || {
                    format!("row {row_num}: skipped entry missing password")
                });
                continue;
            }

            let username = columns
                .username
                .and_then(|idx| fields.get(idx))
                .map(|value| value.trim().to_owned())
                .unwrap_or_default();
            let title = opt_field(&fields, columns.title);
            let notes = opt_field(&fields, columns.notes);
            let mut totp_uri = opt_field(&fields, columns.totp);

            if let Some(ref raw_totp) = totp_uri {
                if !is_valid_totp_or_empty(raw_totp) {
                    if let Some(ref mut bad) = totp_uri {
                        bad.zeroize();
                    }
                    totp_uri = None;
                    push_warning_capped(&mut summary.warnings, &mut omitted_warnings, || {
                        format!("row {row_num}: ignored invalid TOTP value")
                    });
                }
            }

            zeroize_string_vec(&mut fields);

            rows_to_import.push(ImportedRow {
                origin,
                username,
                password,
                title,
                notes,
                totp_uri,
            });
        }

        finalize_capped_warnings(&mut summary.warnings, omitted_warnings);
        self.apply_imported_rows(&rows_to_import, &mut summary)?;
        Ok(summary)
    }

    /// Import credentials from a CSV file on disk (capped at 32 MiB).
    ///
    /// On Unix, opens with `O_NOFOLLOW | O_NONBLOCK` and verifies `fstat`
    /// `is_file()` to reject symlinks, FIFOs, and special devices safely.
    pub fn import_csv_file(&self, path: &Path) -> Result<PasswordImportSummary> {
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?
        };
        #[cfg(not(unix))]
        let file = std::fs::File::open(path)?;

        let metadata = file.metadata()?;
        if !metadata.file_type().is_file() {
            return Err(PasswordError::Corrupt(
                "CSV path is not a regular file".to_owned(),
            ));
        }
        if metadata.len() > MAX_CSV_IMPORT_BYTES as u64 {
            return Err(PasswordError::Corrupt(format!(
                "CSV file exceeds maximum allowed size of {MAX_CSV_IMPORT_BYTES} bytes"
            )));
        }

        let mut bytes = Zeroizing::new(Vec::with_capacity(
            usize::try_from(metadata.len()).unwrap_or(0),
        ));
        file.take(MAX_CSV_IMPORT_BYTES as u64 + 1)
            .read_to_end(&mut *bytes)?;
        if bytes.len() > MAX_CSV_IMPORT_BYTES {
            return Err(PasswordError::Corrupt(format!(
                "CSV file exceeds maximum allowed size of {MAX_CSV_IMPORT_BYTES} bytes"
            )));
        }

        self.import_csv_bytes(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FixedKeyProvider, KEY_LEN, PasswordVault};

    fn test_vault() -> PasswordVault {
        PasswordVault::open_in_memory(&FixedKeyProvider([17; KEY_LEN])).unwrap()
    }

    #[test]
    fn imports_apple_passwords_csv_with_bom_multiline_notes_and_otpauth() {
        let vault = test_vault();
        let csv = concat!(
            "\u{feff}Title,URL,Username,Password,Notes,OTPAuth\r\n",
            "\"Bank, Main\",\"https://bank.example.com/login\",\"alice@example.com\",\"s3cr3t\"\"pw\",\"Line 1\r\nLine 2, with comma\",\"otpauth://totp/Bank:alice%40example.com?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Bank&digits=8\"\r\n",
            "Bare Domain,github.com,alice_gh,gh-secret,,\r\n",
        );

        let summary = vault.import_csv_bytes(csv.as_bytes()).unwrap();
        assert_eq!(summary.imported, 2);
        assert_eq!(summary.updated, 0);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.totp_imported, 1);
        assert!(summary.warnings.is_empty());

        let bank_creds = vault
            .find_credentials_for_url("https://app.bank.example.com/dashboard")
            .unwrap();
        assert_eq!(bank_creds.len(), 1);
        assert_eq!(bank_creds[0].origin, "https://bank.example.com");
        assert_eq!(bank_creds[0].username, "alice@example.com");
        assert_eq!(bank_creds[0].password, "s3cr3t\"pw");
        assert_eq!(bank_creds[0].title.as_deref(), Some("Bank, Main"));
        assert_eq!(
            bank_creds[0].notes.as_deref(),
            Some("Line 1\r\nLine 2, with comma")
        );
        assert!(bank_creds[0].totp_uri.is_some());
        assert_eq!(
            PasswordVault::generate_totp_for_credential(&bank_creds[0], 59).as_deref(),
            Some("94287082")
        );

        let gh_creds = vault.get_for_origin("https://github.com").unwrap();
        assert_eq!(gh_creds.len(), 1);
        assert_eq!(gh_creds[0].password, "gh-secret");
        assert_eq!(gh_creds[0].title.as_deref(), Some("Bare Domain"));
        assert_eq!(gh_creds[0].notes, None);
        assert_eq!(gh_creds[0].totp_uri, None);
    }

    #[test]
    fn imports_pt_br_apple_passwords_headers() {
        let vault = test_vault();
        let csv = concat!(
            "Título,Site,Nome de Usuário,Senha,Notas,OTPAuth\n",
            "\"Alugue\",\"https://www.alugue.com.br/entrar\",\"enrique\",\"minha-senha-pt\",\"conta principal\",\"otpauth://totp/Alugue:enrique?secret=JBSWY3DPEHPK3PXP\"\n",
        );

        let summary = vault.import_csv_bytes(csv.as_bytes()).unwrap();
        assert_eq!(summary.imported, 1);
        assert_eq!(summary.totp_imported, 1);

        let creds = vault
            .find_credentials_for_url("https://alugue.com.br")
            .unwrap();
        assert_eq!(creds.len(), 1);
        assert_eq!(creds[0].origin, "https://www.alugue.com.br");
        assert_eq!(creds[0].username, "enrique");
        assert_eq!(creds[0].password, "minha-senha-pt");
        assert_eq!(creds[0].title.as_deref(), Some("Alugue"));
    }

    #[test]
    fn imports_chrome_and_bitwarden_and_updates_duplicates() {
        let vault = test_vault();

        // First import from Bitwarden (includes a secure note without URL/password and an android app).
        let bitwarden_csv = concat!(
            "folder,favorite,type,name,notes,fields,reprompt,login_uri,login_username,login_password,login_totp\n",
            ",,login,Instagram,ig note,,,https://www.instagram.com/accounts/login/,alice_ig,old-ig-pass,JBSWY3DPEHPK3PXP\n",
            ",,note,Secure Note,just a note,,,,,,\n",
            ",,login,Android App,,,,,android://com.example.app,bob,app-pass,\n",
        );
        let first = vault.import_csv_bytes(bitwarden_csv.as_bytes()).unwrap();
        assert_eq!(first.imported, 1);
        assert_eq!(first.updated, 0);
        assert_eq!(first.skipped, 2);
        assert_eq!(first.totp_imported, 1);

        // Second import from Chrome updates password while keeping existing TOTP secret.
        let chrome_csv = concat!(
            "name,url,username,password,note\n",
            "Instagram Updated,https://www.instagram.com/,alice_ig,new-ig-pass,updated note\n",
            "Local Dev,localhost:3000/login,dev,dev-pass,\n",
        );
        let second = vault.import_csv_bytes(chrome_csv.as_bytes()).unwrap();
        assert_eq!(second.imported, 1);
        assert_eq!(second.updated, 1);
        assert_eq!(second.skipped, 0);
        assert_eq!(second.totp_imported, 0);

        let ig = vault.get_for_origin("https://www.instagram.com").unwrap();
        assert_eq!(ig.len(), 1);
        assert_eq!(ig[0].password, "new-ig-pass");
        assert_eq!(ig[0].title.as_deref(), Some("Instagram Updated"));
        assert_eq!(ig[0].notes.as_deref(), Some("updated note"));
        assert_eq!(ig[0].totp_uri.as_deref(), Some("JBSWY3DPEHPK3PXP"));

        assert_eq!(
            vault
                .get_password("https://localhost:3000", "dev")
                .unwrap()
                .as_deref(),
            Some("dev-pass")
        );
    }

    #[test]
    fn excludes_internal_skips_malformed_and_keeps_warnings_secret_free() {
        let vault = test_vault();
        let csv = concat!(
            "Title,URL,Username,Password,Notes,OTPAuth\n",
            "Timpim Token,https://timpim-ai.internal,timpim-ai-token,super-secret-internal-token,,\n",
            "Missing Pass,https://example.com,alice_no_pw,,note-secret,\n",
            "Bad TOTP,https://ok.example,user_ok,super-secret-password-ok,,not-valid-base32-0189\n",
            "\"Unclosed Quote,https://broken.example,bob,super-secret-broken\n",
        );

        let summary = vault.import_csv_bytes(csv.as_bytes()).unwrap();
        assert_eq!(summary.imported, 1);
        assert_eq!(summary.updated, 0);
        assert_eq!(summary.skipped, 3);
        assert_eq!(summary.totp_imported, 0);
        assert!(
            vault
                .get_for_origin("https://timpim-ai.internal")
                .unwrap()
                .is_empty()
        );

        let summary_debug = format!("{summary:?}");
        for secret in [
            "super-secret-internal-token",
            "super-secret-password-ok",
            "super-secret-broken",
            "timpim-ai-token",
            "alice_no_pw",
            "user_ok",
            "note-secret",
            "not-valid-base32-0189",
        ] {
            assert!(
                !summary_debug.contains(secret),
                "summary Debug leaked sensitive token `{secret}`: {summary_debug}"
            );
            for warning in &summary.warnings {
                assert!(
                    !warning.contains(secret),
                    "warning leaked sensitive token `{secret}`: {warning}"
                );
            }
        }
    }

    #[test]
    fn import_csv_file_respects_size_limit_and_roundtrips() {
        let vault = test_vault();
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("firefox.csv");
        std::fs::write(
            &csv_path,
            "\"url\",\"username\",\"password\",\"httpRealm\"\n\"https://example.org\",\"carol\",\"ff-pass\",\"\"\n",
        )
        .unwrap();

        let summary = vault.import_csv_file(&csv_path).unwrap();
        assert_eq!(summary.imported, 1);
        assert_eq!(
            vault
                .get_password("https://example.org", "carol")
                .unwrap()
                .as_deref(),
            Some("ff-pass")
        );

        // Oversized input (> 32 MiB) is rejected cleanly before parsing.
        let oversized = vec![b'a'; MAX_CSV_IMPORT_BYTES + 1];
        assert!(matches!(
            vault.import_csv_bytes(&oversized),
            Err(PasswordError::Corrupt(_))
        ));
    }

    #[test]
    fn warnings_are_capped_at_100_with_omitted_summary_and_symlinks_rejected() {
        let vault = test_vault();
        let mut csv = String::from("Title,URL,Username,Password\n");
        for i in 0..150 {
            csv.push_str(&format!("Missing{i},https://example.com,user{i},\n"));
        }
        let summary = vault.import_csv_bytes(csv.as_bytes()).unwrap();
        assert_eq!(summary.skipped, 150);
        assert_eq!(summary.warnings.len(), MAX_CSV_WARNINGS);
        assert_eq!(
            summary.warnings.last().map(String::as_str),
            Some("51 additional warnings omitted")
        );

        // Exactly 100 warnings: keep all 100 with no omitted suffix.
        let mut exact_csv = String::from("Title,URL,Username,Password\n");
        for i in 0..MAX_CSV_WARNINGS {
            exact_csv.push_str(&format!("Missing{i},https://example.com,user{i},\n"));
        }
        let exact_summary = vault.import_csv_bytes(exact_csv.as_bytes()).unwrap();
        assert_eq!(exact_summary.warnings.len(), MAX_CSV_WARNINGS);
        assert!(
            !exact_summary
                .warnings
                .last()
                .unwrap()
                .contains("additional warnings omitted")
        );

        // Mid-row parser error must not leak or retain partial row fields.
        let mut parser = CsvStreamParser::new("secret-pw,\"bad\"trailing\n");
        assert!(matches!(parser.next_record(), Some(ParsedRow::Malformed)));

        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let real_csv = dir.path().join("real.csv");
            std::fs::write(
                &real_csv,
                "url,username,password\nhttps://example.com,a,b\n",
            )
            .unwrap();
            let link_csv = dir.path().join("link.csv");
            std::os::unix::fs::symlink(&real_csv, &link_csv).unwrap();
            assert!(
                vault.import_csv_file(&link_csv).is_err(),
                "import_csv_file must reject Unix symlinks via O_NOFOLLOW"
            );
            assert!(
                vault.import_csv_file(dir.path()).is_err(),
                "import_csv_file must reject non-regular files (directories)"
            );
        }
    }
}
