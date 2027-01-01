// Copyright 2018 The Go Authors. All rights reserved.
// Use of this source code is governed by a BSD-style
// license that can be found in the LICENSE file.

// fmt's Errorf and the error types it returns, from Go 1.27's fmt/errors.go.
//
// Go's printer records the operand of each %w as it formats. The printer here
// is a host function, so the format is read for them first: a %w whose operand
// is an error becomes the %v it prints as, and any other keeps its verb, which
// the printer reports as a bad one.

package fmt

type wrapError struct {
	msg string
	err error
}

func (e *wrapError) Error() string {
	return e.msg
}

func (e *wrapError) Unwrap() error {
	return e.err
}

type wrapErrors struct {
	msg  string
	errs []error
}

func (e *wrapErrors) Error() string {
	return e.msg
}

func (e *wrapErrors) Unwrap() []error {
	return e.errs
}

func errorf(format string, a ...any) error {
	verbs, wrappedErrs := wrapVerbs(format, a)
	s := fmt.Sprintf(verbs, a...)
	switch len(wrappedErrs) {
	case 0:
		return fmt.Errorf("%s", s)
	case 1:
		w := &wrapError{msg: s}
		w.err, _ = a[wrappedErrs[0]].(error)
		return w
	}
	sortInts(wrappedErrs)
	var errs []error
	for i, argNum := range wrappedErrs {
		if i > 0 && wrappedErrs[i-1] == argNum {
			continue
		}
		if e, ok := a[argNum].(error); ok {
			errs = append(errs, e)
		}
	}
	return &wrapErrors{s, errs}
}

func sortInts(x []int) {
	for i := 1; i < len(x); i++ {
		for j := i; j > 0 && x[j] < x[j-1]; j-- {
			x[j], x[j-1] = x[j-1], x[j]
		}
	}
}

// wrapVerbs returns format with each %w of an error operand as %v, and the
// indices of those operands.
func wrapVerbs(format string, a []any) (string, []int) {
	f := []byte(format)
	var wrapped []int
	argNum := 0
	argNumber := func(i int) int {
		if i < len(f) && f[i] == '[' {
			n := 0
			for i++; i < len(f) && f[i] != ']'; i++ {
				n = n*10 + int(f[i]-'0')
			}
			argNum = n - 1
			i++
		}
		return i
	}
	// A width or precision: digits, or an operand.
	number := func(i int) int {
		i = argNumber(i)
		if i < len(f) && f[i] == '*' {
			argNum++
			return i + 1
		}
		for i < len(f) && '0' <= f[i] && f[i] <= '9' {
			i++
		}
		return i
	}
	for i := 0; i < len(f); i++ {
		if f[i] != '%' {
			continue
		}
		i++
		for i < len(f) && (f[i] == '#' || f[i] == '0' || f[i] == '+' || f[i] == '-' || f[i] == ' ') {
			i++
		}
		i = number(i)
		if i < len(f) && f[i] == '.' {
			i = number(i + 1)
		}
		i = argNumber(i)
		if i >= len(f) {
			break
		}
		if f[i] == '%' {
			continue
		}
		if f[i] == 'w' && argNum >= 0 && argNum < len(a) {
			if _, ok := a[argNum].(error); ok {
				f[i] = 'v'
				wrapped = append(wrapped, argNum)
			}
		}
		argNum++
	}
	return string(f), wrapped
}
