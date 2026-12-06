# tex-japanese-formatter-for-zed

日本語の学術文書向けに，読点「、」を全角カンマ「，」に，句点「。」を全角ピリオド「．」に変換する Zed 拡張機能である．

## 対象とする言語

既定の対象は LaTeX である．他は `targetLanguages` に追加すると対象になる．

| Zed の言語名 | `targetLanguages` の値 | 変換する範囲 |
|---|---|---|
| LaTeX | `latex` | 文書全体 |
| Plain Text | `plaintext` | 文書全体 |
| Markdown | `markdown` | 本文と frontmatter の値 |
| MDX | `mdx` | 本文と frontmatter の値 |

### Markdown／MDX で変換しないもの

- コードブロック，インラインコード
- 数式（`$...$`，`$$...$$`）
- URL（リンク先，自動リンク）．ただし，`<>` で囲まずに書いた URL は，最初の ASCII 以外の文字から後ろを本文として変換する（`（https://example.com）を参照、` の `）を参照、`）．その部分にあるインラインコードやリンク先などは，この一覧のとおり変換しない
- 画像の代替テキスト，リンクの title
- 参照リンクと脚注のラベル（`[参照]`，`[参照][]` の形のリンクの文字を含む）
- HTML のタグと HTML ブロック（Markdown のみ）
- コード系の要素（`code`，`kbd`，`samp`，`pre`，`script`，`style`）の中身
- `import` / `export` 文，`{式}`，JSX の属性値（MDX のみ）
- frontmatter のキーとコメント，TOML の frontmatter（`+++`）

Markdown／MDX として解析できない文書（MDX で JSX のタグが閉じていないなど）は変換せず，ログに警告を出す．frontmatter を YAML として解析できないときは，frontmatter だけを変換せず，ログに警告を出す．本文は変換する．

## 設定

`settings.json` に記述する．以下は Markdown と MDX を対象に加える例である．

```json
{
  "lsp": {
    "tex-japanese-formatter": {
      "settings": {
        "enabled": true,
        "formatOnSave": true,
        "targetLanguages": ["latex", "markdown", "mdx"],
        "frontmatterExcludeKeys": ["slug", "category"]
      }
    }
  }
}
```

| 項目 | 型 | 既定値 | 説明 |
|---|---|---|---|
| `enabled` | boolean | `true` | 拡張機能を有効にするか |
| `formatOnSave` | boolean | `true` | フォーマットを実行するか |
| `targetLanguages` | array | `["latex"]` | 変換する言語 |
| `frontmatterExcludeKeys` | array | `[]` | 値を変換しない frontmatter のトップレベルのキー |

### 他のフォーマッタと併用する

Markdown や MDX など，Prettier や他の言語サーバを使う言語では，このフォーマッタを明示的に指定する．

```json
{
  "languages": {
    "Markdown": {
      "format_on_save": "on",
      "formatter": [
        "prettier",
        { "language_server": { "name": "tex-japanese-formatter" } }
      ]
    },
    "MDX": {
      "format_on_save": "on",
      "formatter": [
        { "external": { "command": "prettier", "arguments": ["--stdin-filepath", "{buffer_path}"] } },
        { "language_server": { "name": "tex-japanese-formatter" } }
      ]
    }
  }
}
```
