package main

import (
	"errors"
	"fmt"
	"io"
)

var ErrA = errors.New("a")
var ErrB = errors.New("b")

func wrapf(err error, format string, args ...any) error {
	return fmt.Errorf(format+": %w", append(args, err)...)
}

type MyErr struct{ c int }

func (m MyErr) Error() string { return fmt.Sprint("my", m.c) }

func main() {
	e := fmt.Errorf("x: %w", ErrA)
	fmt.Printf("%v %T %q\n", e, e, e)
	fmt.Println(errors.Is(e, ErrA), errors.Unwrap(e) == ErrA)
	e = fmt.Errorf("%w and %w %d", ErrA, ErrB, 3)
	fmt.Printf("%v %T %v %v\n", e, e, errors.Is(e, ErrB), errors.Unwrap(e))
	e = wrapf(io.EOF, "read %d of %s", 3, "f")
	fmt.Printf("%v %T %v\n", e, e, errors.Is(e, io.EOF))
	ef := fmt.Errorf
	e = ef("v %w", MyErr{4})
	var m MyErr
	fmt.Println(e, errors.As(e, &m), m.c)
	e = ef("plain %d", 4)
	fmt.Printf("%v %T\n", e, e)
	fmt.Println(fmt.Errorf("bad %w", 3))
	var ne error
	fmt.Println(fmt.Errorf("nil %w", ne), errors.Unwrap(fmt.Errorf("nil %w", ne)) == nil)
	fmt.Println(fmt.Errorf("%[2]w %[1]d", 1, ErrA), errors.Is(fmt.Errorf("%[2]w %[1]d", 1, ErrA), ErrA))
	fmt.Println(fmt.Errorf("100%% %-5s|%+w", "a", ErrB))
	fmt.Println(fmt.Errorf("%w", fmt.Errorf("in: %w", ErrA)))
	fmt.Printf("%w\n", ErrA)
	fmt.Printf("%w %v\n", MyErr{1}, 3)
	fmt.Println(fmt.Sprintf("%w", 4), fmt.Errorf("no args"))
	fmt.Println(fmt.Errorf("%*d %w", 5, 42, ErrA))
	fmt.Printf("%#v\n", errors.New("z") == nil)
}
