// Package regexp, Go's own source: matching, the Find / FindAll / Submatch /
// Index families, replacement with `$n` expansion and a func, Split, named
// groups, compile errors, QuoteMeta, anchors and word boundaries (the
// backtracker's empty-width assertions), `\Q…\E` literals, case folding, and
// the one-pass matcher an anchored pattern selects.
package main

import (
	"fmt"
	"regexp"
	"strings"
)

var email = regexp.MustCompile(`(\w+)@(\w+)\.com`)

func main() {
	s := "alice@example.com, bob@test.com"
	fmt.Println(email.MatchString(s))
	fmt.Println(email.FindString(s))
	fmt.Println(email.FindAllString(s, -1))
	fmt.Println(email.FindStringSubmatch(s))
	fmt.Println(email.FindAllStringSubmatchIndex(s, -1))
	fmt.Println(email.ReplaceAllString(s, "$2:$1"))
	fmt.Println(email.NumSubexp(), email.String())

	d := regexp.MustCompile(`\d+`)
	fmt.Println(d.FindAllString("a1 b22 c333", 2))
	fmt.Println(d.Split("a1b22c", -1))
	fmt.Println(d.ReplaceAllStringFunc("x9y10", func(m string) string { return "<" + m + ">" }))
	fmt.Println(d.FindStringIndex("abc"), d.FindStringIndex("ab12"))

	_, err := regexp.Compile(`a(b`)
	fmt.Println(err)
	_, err = regexp.Compile(`x**`)
	fmt.Println(err)

	n := regexp.MustCompile(`(?P<year>\d{4})-(?P<month>\d{2})`)
	fmt.Println(n.SubexpNames(), n.SubexpIndex("month"))
	m := n.FindStringSubmatch("on 2024-07")
	fmt.Println(m[n.SubexpIndex("year")], m[n.SubexpIndex("month")])
	fmt.Println(n.ReplaceAllString("2024-07", "${month}/${year}"))

	fmt.Println(regexp.QuoteMeta("a.b*c"))
	ok, _ := regexp.MatchString(`^[a-z]+$`, "hello")
	fmt.Println(ok)
	fmt.Printf("%q\n", regexp.MustCompile(`a*`).FindAllString("baaab", -1))
	fmt.Println(regexp.MustCompile(`(?i)héllo`).MatchString("HÉLLO"))

	for _, p := range []string{`^a`, `a$`, `^a$`, `\bgo\b`, `\Bo`, `\Qa.b\E`, `(?m)^b$`} {
		re := regexp.MustCompile(p)
		fmt.Println(p, re.MatchString("a"), re.MatchString("go on"), re.MatchString("xa.by"), re.MatchString("a\nb"))
	}

	words := regexp.MustCompile(`[[:alpha:]]+`)
	fmt.Println(strings.Join(words.FindAllString("one, two; three!", -1), "|"))
	fmt.Println(regexp.MustCompile(`(a|ab)(c|bcd)(d*)`).FindStringSubmatch("abcd"))
	fmt.Println(regexp.MustCompile(`^(\w+)\s*=\s*(.*)$`).FindStringSubmatch("key = some value"))
	fmt.Println(string(regexp.MustCompile(`o`).ReplaceAll([]byte("foo"), []byte("0"))))
	fmt.Println(regexp.MustCompile(`a.`).LiteralPrefix())
}
