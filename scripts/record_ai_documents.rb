# frozen_string_literal: true

# Record the text discourse-ai's SandboxedDocumentExtractor finds in
# documents made here, for tests/ai_documents_recorded.rs to compare with:
# each file with its text, or null where the extractor fails. Nothing is
# saved. scripts/record-ai-documents runs it on the reference agent.

require "zip"

SCHEMES = "tel| SMS "
$cases = []

def add(name, format, bytes)
  text =
    begin
      # allowed_href_schemes is a site setting the extractor reads.
      DiscourseAi::Completions::SandboxedDocumentExtractor.extract_text(format, write(format, bytes))
    rescue Discourse::Utils::CommandError => e
      puts "#{format} #{name}: #{e.message.lines.grep(/Error|error/).first.to_s.strip[0, 160]}"
      nil
    end
  $cases << { name: name, format: format, base64: Base64.strict_encode64(bytes), text: text }
end

def write(format, bytes)
  path = "/tmp/ai-document.#{format}"
  File.binwrite(path, bytes)
  path
end

def zip(entries)
  Zip::OutputStream
    .write_buffer do |out|
      entries.each do |name, content|
        out.put_next_entry(name)
        out.write(content)
      end
    end
    .string
end

W = 'xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"'
def word(body) = %(<?xml version="1.0" encoding="UTF-8"?>\n<w:document #{W}><w:body>#{body}</w:body></w:document>)
def para(text) = "<w:p><w:r><w:t>#{text}</w:t></w:r></w:p>"
def item(text, num, lvl = 0) =
  %(<w:p><w:pPr><w:numPr><w:ilvl w:val="#{lvl}"/><w:numId w:val="#{num}"/></w:numPr></w:pPr><w:r><w:t>#{text}</w:t></w:r></w:p>)
def docx(name, body, more = {}) = add(name, "docx", zip({ "word/document.xml" => word(body) }.merge(more)))

docx "breaks", <<~XML
  <w:p>
    <w:r><w:t>Hello</w:t><w:tab/><w:t xml:space="preserve"> world </w:t></w:r>
    <w:r><w:br/><w:t>  after a break</w:t><w:cr/></w:r>
  </w:p>
  <w:p/>
  #{para("Second   ")}#{para("&amp; &lt;b&gt; &#233; &#x1F600; &nbsp;| &bogus; |")}
  #{para("café ünïcode 日本語 \u00A0 end")}
XML
part = ->(t) { word(para(t)) }
add "parts", "docx", zip(
      "word/footer1.xml" => part["Footer"],
      "word/header10.xml" => part["Header ten"],
      "word/header2.xml" => part["Header two"],
      "word/comments.xml" => part["Comment"],
      "word/document.xml" => part["Body"],
      "word/endnotes.xml" => part["Endnote"],
      "word/footnotes.xml" => part["Footnote"],
      "word/header.xml" => part["Not a part"],
    )
docx "images", <<~XML
  <w:p><w:r><w:t>See </w:t></w:r><w:r><w:drawing><x:inline xmlns:x="urn:x">
    <x:docPr id="1" name="P" descr=" a\ndiagram " title="Flow" alt="Flow"/><x:cNvPr descr="More"/><x:other descr="No"/>
  </x:inline></w:drawing></w:r><w:r><w:t> and </w:t></w:r><w:r><w:pict><v:shape xmlns:v="urn:v" alt="Old"/></w:pict></w:r></w:p>
XML
docx "nested text box", "<w:p><w:r><w:t>Outer</w:t></w:r><w:r><w:pict><w:txbx>#{para("Inner")}</w:txbx></w:pict></w:r></w:p>"
levels =
  %w[decimal lowerLetter upperLetter lowerRoman upperRoman ordinal decimalZero none]
    .each_with_index
    .map { |f, i| %~<w:lvl w:ilvl="#{i}"><w:start w:val="#{i + 1}"/><w:numFmt w:val="#{f}"/><w:lvlText w:val="%1.%#{i + 1})"/></w:lvl>~ }
    .join
numbering = <<~XML
  <w:numbering #{W}>
    <w:abstractNum w:abstractNumId="1">#{levels}</w:abstractNum>
    <w:abstractNum w:abstractNumId="2">
      <w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/><w:lvlText w:val="\u{F0B7}"/></w:lvl>
      <w:lvl w:ilvl="1"><w:numFmt w:val="bullet"/><w:lvlText w:val="-"/></w:lvl>
      <w:lvl w:ilvl="2"/>
    </w:abstractNum>
    <w:num w:numId="7"><w:abstractNumId w:val="1"/></w:num>
    <w:num w:numId="8"><w:abstractNumId w:val="2"/></w:num>
    <w:num w:numId="9"><w:abstractNumId w:val="1"/>
      <w:lvlOverride w:ilvl="0"><w:startOverride w:val="28"/></w:lvlOverride>
      <w:lvlOverride w:ilvl="1"><w:lvl><w:numFmt w:val="lowerLetter"/></w:lvl></w:lvlOverride>
      <w:lvlOverride w:ilvl="8"/>
    </w:num>
  </w:numbering>
XML
items =
  [[7, 0], [7, 0], [7, 1], [7, 1], [7, 0], [7, 3], [7, 4], [7, 5], [7, 5], [7, 6], [7, 7], [7, 2]] +
    [[8, 0], [8, 1], [8, 2], [8, 2], [9, 0], [9, 0], [9, 1], [9, 8], [99, 0], [7, 20], [7, 0]]
docx "lists", items.each_with_index.map { |(n, l), i| item("item #{i}", n, l) }.join, "word/numbering.xml" => numbering
add "no parts", "docx", zip("docProps/core.xml" => "<properties/>")
add "in a folder", "docx", zip("doc/word/document.xml" => word(para("Wrapped")))
add "not a zip", "docx", "raw bytes"
add "empty", "docx", ""
docx "mismatched tags", "<w:p><w:r><w:t>One</w:x></w:r></w:p>#{para("Two")}"
add "cut short", "docx", zip("word/document.xml" => word(para("One") + para("Two"))[0..-60])
add "bare text", "docx", zip("word/document.xml" => "no markup")
add "no paragraphs", "docx", zip("word/document.xml" => "<a><t>x</t><t><![CDATA[<y>]]></t></a>")
add "latin1", "docx", zip("word/document.xml" => word(para("caf\xE9")).b)
add "deep", "docx", zip("word/document.xml" => "<a>" * 300 + "<t>deep</t>" + "</a>" * 300)
docx "long", (1..3000).map { |i| para("paragraph #{i} " + "x" * 40) }.join

S = 'xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="urn:r"'
def sheet(rows) = "<worksheet #{S}><sheetData>#{rows}</sheetData></worksheet>"
def str(ref, text) = %(<c #{%(r="#{ref}") if ref} t="inlineStr"><is><t>#{text}</t></is></c>)
workbook = %(<workbook #{S}><sheets><sheet name="People &amp; co" r:id="rId1"/><sheet name="" r:id="rId2"/><sheet name="Lost" r:id="rId9"/><sheet name="Abs" r:id="rId3"/></sheets></workbook>)
rels =
  '<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Target="../xl/./worksheets/sheet2.xml"/><Relationship Id="rId3" Target="/xl/worksheets/sheet3.xml"/></Relationships>'
shared = "<sst #{S}><si><t>Name</t></si><si><t> Al\n ice </t></si><si><r><t>Rich</t></r><r><t> text</t></r></si><si/></sst>"
add "workbook", "xlsx", zip(
      "xl/workbook.xml" => workbook,
      "xl/_rels/workbook.xml.rels" => rels,
      "xl/sharedStrings.xml" => shared,
      "xl/worksheets/sheet1.xml" => sheet(<<~XML),
        <row><c r="A1" t="s"><v>0</v></c><c r="B1"><v>Age</v></c><c r="D1" t="s"><v>-2</v></c></row>
        <row><c r="A2" t="s"><v>1</v></c>#{str("C2", "Engineer")}<c><v>next</v></c></row>
        <row><c r="A3" t="s"><v>2</v></c><c r="B3" t="b"><v>1</v></c><c t="b"><v>0</v></c><c t="b"/><c t="s"><v>99</v></c></row>
        <row><c r="A4"><f>SUM(A1:A3)</f></c><c><f>A1</f><v>3.50</v></c><c t="str"><v>s</v></c><c t="e"><v>#REF!</v></c><c t="n"><v>1E3</v></c></row>
        <row/><row><c r="A6"/></row><row>#{str("C7", "back")}#{str("B7", "wards")}#{str("ZZ7", "far")}#{str(nil, "later")}</row>
      XML
      "xl/worksheets/sheet2.xml" => sheet("<row>#{str("a1", "lower")}</row>"),
      "xl/worksheets/sheet3.xml" => sheet("<row>#{str("A1", "Absolute café")}</row>"),
    )
add "no workbook", "xlsx", zip(
      "xl/worksheets/sheet10.xml" => sheet("<row>#{str(nil, "Ten")}</row>"),
      "xl/worksheets/sheet2.xml" => sheet("<row>#{str(nil, "Two")}</row>"),
    )
add "no sheets", "xlsx", zip("docProps/core.xml" => "<properties/>")
add "not a zip", "xlsx", "raw"

O = 'xmlns:office="urn:o" xmlns:text="urn:t" xmlns:table="urn:tb" xmlns:draw="urn:d"'
def od(kind, body) = zip("content.xml" => %(<?xml version="1.0"?><office:document-content #{O}><office:body><office:#{kind}>#{body}</office:#{kind}></office:body></office:document-content>))
add "text", "odt", od("text", <<~XML)
  <text:h>Title</text:h><text:p>Hello<text:tab/>world<text:line-break/>  second line </text:p>
  <text:p>Run with <text:span>nested <text:span>span</text:span></text:span> A<text:s text:c="3"/>B<text:s/>C</text:p>
  <text:p>  </text:p>
  <text:section><text:p>In a section &#160;café</text:p></text:section>
  <draw:frame><draw:text-box><text:p>Callout</text:p></draw:text-box></draw:frame>
  <text:p><![CDATA[cdata]]>after</text:p>
  <text:other><text:other2><text:p>Deeper</text:p></text:other2></text:other>
XML
add "lists", "odt", od("text", <<~XML)
  <text:list><text:list-header><text:p>Header</text:p></text:list-header>
    <text:list-item><text:p>One</text:p><text:p>Still one</text:p></text:list-item>
    <text:list-item><text:p>Two</text:p><text:list><text:list-item><text:p>Two.a</text:p>
      <table:table><table:table-row><table:table-cell><text:p>cell</text:p></table:table-cell></table:table-row></table:table>
      <text:section><text:list><text:list-item><text:p>Far</text:p></text:list-item></text:list></text:section>
    </text:list-item></text:list></text:list-item></text:list>
XML
add "tables", "odt", od("text", <<~XML)
  <table:table><table:table-header-rows><table:table-row><table:table-cell><text:p>Name</text:p></table:table-cell><table:table-cell/></table:table-row></table:table-header-rows>
    <table:table-row><table:table-cell><text:p>Al</text:p><text:p>ice</text:p></table:table-cell><table:table-cell><text:p> 1 </text:p></table:table-cell></table:table-row>
    <table:table-row><table:table-cell/></table:table-row></table:table>
XML
add "many spaces", "odt", od("text", '<text:p>A<text:s text:c="2147483647"/>B</text:p>')
add "in a folder", "odt", zip("__MACOSX/._content.xml" => "m", "archive/content.xml" => "<body><text><p>Wrapped</p></text></body>")
add "nothing", "odt", zip("META-INF/manifest.xml" => "<manifest/>")
add "sheets", "ods", od("spreadsheet", <<~XML)
  <table:table table:name="Types"><table:table-row>
    <table:table-cell office:value-type="boolean" office:boolean-value="true"/><table:table-cell office:value-type="boolean"/>
    <table:table-cell office:value-type="date" office:date-value="2026-05-04"/><table:table-cell office:value-type="time" office:time-value="PT1H"/>
    <table:table-cell office:value-type="float" office:value="42"/></table:table-row></table:table>
  <table:table><table:table-row>
    <table:table-cell table:number-columns-repeated="3"><text:p>x</text:p></table:table-cell><table:table-cell table:number-columns-repeated="4"/>
    <table:covered-table-cell/><table:table-cell><text:p>y</text:p><text:p>z</text:p></table:table-cell><table:table-cell table:number-columns-repeated="1000"/></table:table-row>
    <table:table-row table:number-rows-repeated="9"><table:table-cell/></table:table-row></table:table>
  <table:table table:name="Empty"/>
  <table:table table:name="Wide"><table:table-row><table:table-cell table:number-columns-repeated="999"><text:p>w</text:p></table:table-cell></table:table-row></table:table>
XML

rtf = ->(name, s) { add name, "rtf", s.b }
rtf["text", "{\\rtf1\\ansi\\ansicpg1252 This is {\\b bold}\\par Caf\\'e9\\par Unicode \\u8212? dash\\tab done\\\n next}"]
rtf["groups", "{\\rtf1{\\fonttbl{\\f0 Arial;}}{\\colortbl;\\red255;}{\\pict\\pngblip abc}{\\*\\custom no}Visible\\par   More {\\info{\\title T}} text}"]
rtf["escapes", "{\\rtf1 literal \\{brace\\} \\\\slash a\\~b c\\-d e\\_f \\'zz \\'4 \\emdash\\bullet\\lquote x\\rquote\\ldblquote y\\rdblquote \\cell z\\row}"]
rtf["unicode", "{\\rtf1\\uc2\\u-10179\\'5f\\'5f\\u-8704??end{\\uc0\\u233 x}\\u233\\par y\\u20013\\'d6\\'d0 z\\u{12}}"]
rtf["binary", "{\\rtf1 a\\bin4 }}}}b\\bin-3 c\\bin c{\\pict\\bin3 }}}}d}"]
[437, 850, 866, 874, 932, 936, 949, 950, 1250, 1251, 1255, 1258, 65_001, 20_127, 20_850, 28_591, 0, 12_345].each do |cp|
  rtf["codepage #{cp}", "{\\rtf1\\ansicpg#{cp} A\\'e9\\'80\\'a5 \xD0\xCF z}"]
end
%w[ansi mac pc pca].each { |cs| rtf[cs, "{\\rtf1\\#{cs} \\'e9\\'80\\'d5}"] }
rtf["deep", "{" * 120 + "x" + "}" * 120]
rtf["unbalanced", "}}{\\rtf1 a}b\\"]
rtf["not rtf", "just text\r\nover lines"]

html = ->(name, s) { add name, "html", s.b }
SiteSetting.stubs(:allowed_href_schemes).returns(SCHEMES) if SiteSetting.respond_to?(:stubs)
SiteSetting.singleton_class.prepend(Module.new { def allowed_href_schemes = SCHEMES })
html["structure", <<~HTML]
  <html><head><title>T</title></head><body><h2> Ti<i>t</i>le </h2><p>A <i>word</i>, <b>bold <em>both</em></b>,  <code>co  de</code>.<br>next</p>
  <ul><li>x<ul><li>y</li><li></li><li>z <ol><li>deep</li></ol></li></ul></li><li>w</li></ul><ol><li></li><li>two</li></ol>
  <blockquote><p>one</p><p>two  </p></blockquote><pre>  a
    b
  </pre><hr><h1></h1><i> </i><dl><dt>t<dd>d</dl><custom>in <span>line</span></custom></body></html>
HTML
html["links", %w[http://a.b /x //x #y ?z javascript:alert(1) MAILTO:a@b tel:1 sms:2 data:x x].map { |h| %(<a href=" #{h} ">l</a> <a href="#{h}"> </a>) }.join("|") + "<a>none</a>"]
html["tables", "<table><caption>c</caption><tr><th>a</th><th> b\n c </th><td></td></tr><tr><td></td></tr><tr><td><table><tr><td>in</td><td>ner</td></tr></table></td><td><p>p</p><p>q</p></td></tr></table>"]
html["dropped", "<p hidden>h</p><script>s</script><style>s</style><noscript>n</noscript><template>t</template><svg><text>g</text></svg><iframe>i</iframe><object>o</object><!-- c --><p>kept&nbsp;x\u00A0</p><math><mi>m</mi></math><textarea>ta</textarea>"]
html["bytes", "<p>caf\xFF\xFEe caf\xC3\xA9</p>"]
html["bom", "\u{FEFF}<p>bom</p>"]
html["empty", ""]
html["blank", "  \n"]
html["bare", "just text\n\n\n\nmore &lt;b&gt;"]
html["deep", "<div>" * 200 + "deep" + "</div>" * 200]
html["too deep", "<div>" * 500 + "deep"]
html["long", "<p>#{"word " * 30_000}</p>"]

File.write(ARGV[0], JSON.pretty_generate($cases))
puts "#{$cases.size} documents"
