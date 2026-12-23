//! Additional query terms for web, CLI and library code. See docs/terminology-sources.md.
pub(super) const EXTENDED: &[(&str, &str)] = &[
    // HTTP, routing and transport.
    ("перенаправ", "redirect redirects"),
    ("редирект", "redirect redirects"),
    ("маршрут", "route routes routing"),
    ("домен", "domain domains"),
    ("прокси", "proxy proxies"),
    ("протокол", "protocol"),
    ("сокет", "socket sockets"),
    ("хост", "host hostname"),
    ("браузер", "browser"),
    ("сертификат", "certificate cert"),
    ("аутентификац", "authentication authenticate"),
    ("авторизац", "authorization authorize"),
    ("сесси", "session sessions"),
    ("сеанс", "session sessions"),
    ("ресурс", "resource resources"),
    ("содержим", "content"),
    ("сжат", "compress compressed compression"),
    ("распаков", "unpack decompress"),
    ("привяз", "bind binding"),
    ("обработчик", "handler handlers"),
    ("перехватчик", "interceptor interceptors hook"),
    ("диапазон", "range ranges"),
    // Parsing and validation.
    ("парсер", "parser parse"),
    ("разделител", "separator delimiter sep"),
    ("пробел", "space whitespace"),
    ("кавыч", "quote quotes"),
    ("экранир", "escape escaped"),
    ("префикс", "prefix"),
    ("суффикс", "suffix"),
    ("подстрок", "substring substr"),
    ("шаблон", "pattern template"),
    ("идентификатор", "identifier"),
    ("лексем", "token tokens"),
    ("символ", "char character symbol"),
    ("атрибут", "attribute attr attrs"),
    ("схем", "scheme schema"),
    ("декодир", "decode decoder"),
    ("сериализ", "serialize serializer"),
    ("десериализ", "deserialize deserializer"),
    ("преобраз", "convert converter conversion"),
    ("нормализ", "normalize normalized"),
    ("некоррект", "invalid malformed"),
    ("недопустим", "invalid"),
    ("обязательн", "required"),
    ("необязательн", "optional"),
    ("неизвестн", "unknown"),
    ("отрицательн", "negative"),
    ("положительн", "positive"),
    ("максим", "max maximum"),
    ("миним", "min minimum"),
    // CLI, files and I/O.
    ("терминал", "terminal tty"),
    ("консол", "console"),
    ("оболочк", "shell"),
    ("подкоманд", "subcommand"),
    ("подсказ", "hint prompt"),
    ("подтвержд", "confirm confirmation"),
    ("справк", "help"),
    ("флаг", "flag flags"),
    ("переменн", "variable variables var"),
    ("окружен", "environment env"),
    ("ввод", "input stdin"),
    ("вывод", "output stdout"),
    ("печат", "print echo"),
    ("чтен", "read readable"),
    ("прочит", "read"),
    ("буфер", "buffer buffered"),
    ("каталог", "directory dir"),
    ("директори", "directory dir"),
    ("расширен", "extension extensions"),
    ("дескриптор", "descriptor"),
    ("закры", "close closed"),
    ("откры", "open opened"),
    // Collections and library operations.
    ("массив", "array arrays"),
    ("кортеж", "tuple tuples"),
    ("булев", "bool boolean"),
    ("итератор", "iterator iter"),
    ("элемент", "item items element"),
    ("коллекц", "collection collections"),
    ("индекс", "index indices"),
    ("экземпляр", "instance isinstance"),
    ("свойств", "property properties"),
    ("конструктор", "constructor"),
    ("копир", "copy clone"),
    ("сравн", "compare comparison"),
    ("сортир", "sort sorted"),
    ("фильтр", "filter filtered"),
    ("усеч", "truncate truncated"),
    ("инициализ", "init initialize"),
    ("дубликат", "duplicate duplicates"),
    ("регистрац", "register registration"),
    ("задани", "job"),
];

#[cfg(test)]
mod tests {
    use super::EXTENDED;

    #[test]
    fn search33_prefixes_do_not_shadow_each_other() {
        for (i, &(stem, aliases)) in EXTENDED.iter().enumerate() {
            assert!(stem.chars().count() >= 4, "{stem}");
            assert!(stem.chars().all(|c| matches!(c, 'а'..='я' | 'ё')));
            for &(other, _) in &EXTENDED[..i] {
                assert!(
                    !stem.starts_with(other) && !other.starts_with(stem),
                    "{stem} {other}"
                );
            }
            assert!((1..=3).contains(&aliases.split_whitespace().count()));
            for alias in aliases.split(' ') {
                assert!(alias.len() >= 3 && alias.bytes().all(|c| c.is_ascii_lowercase()));
            }
        }
    }

    #[test]
    fn search33_inflected_terms_reach_identifier_tokens() {
        for (word, token) in [
            ("перенаправления", "redirect"),
            ("разделителем", "delimiter"),
            ("терминале", "terminal"),
            ("кортежи", "tuple"),
        ] {
            let (_, names) = EXTENDED
                .iter()
                .find(|(stem, _)| word.starts_with(stem))
                .unwrap();
            assert!(names.split_whitespace().any(|name| name == token), "{word}");
        }
    }
}
