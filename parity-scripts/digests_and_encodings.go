// Digests (`crypto/md5`, `sha1`, `sha256`, `hash/crc32`, `hash/fnv`) and byte
// encodings (`encoding/hex`, `base64`, `binary`).
package main

import (
	"crypto/md5"
	"crypto/sha1"
	"crypto/sha256"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"fmt"
	"hash/crc32"
	"hash/fnv"
	"io"
)

func main() {
	data := []byte("hello, world")
	fmt.Printf("%x\n", md5.Sum(data))
	fmt.Printf("%x\n", sha1.Sum(data))
	fmt.Printf("%x\n", sha256.Sum256(data))
	h := sha256.New()
	h.Write([]byte("hello, "))
	io.WriteString(h, "world")
	fmt.Println(hex.EncodeToString(h.Sum(nil)), h.Size(), h.BlockSize())
	long := make([]byte, 200)
	for i := range long {
		long[i] = byte(i)
	}
	m := md5.New()
	m.Write(long)
	s := sha1.New()
	s.Write(long)
	fmt.Printf("%x %x\n", m.Sum(nil), s.Sum(nil))
	fmt.Printf("%x\n", sha256.Sum224(long))
	fmt.Println(crc32.ChecksumIEEE(data), crc32.Checksum(data, crc32.MakeTable(crc32.Castagnoli)))
	f := fnv.New32a()
	f.Write(data)
	g := fnv.New64a()
	g.Write(data)
	fmt.Println(f.Sum32(), g.Sum64())

	e := base64.StdEncoding.EncodeToString([]byte("any carnal pleas>?"))
	fmt.Println(e, base64.URLEncoding.EncodeToString([]byte{0xfb, 0xff}), base64.RawStdEncoding.EncodeToString([]byte("a")))
	d, err := base64.StdEncoding.DecodeString(e)
	fmt.Println(string(d), err)
	_, err = base64.StdEncoding.DecodeString("a$b=")
	fmt.Println(err)
	b, err := hex.DecodeString("deadBEEF")
	fmt.Println(b, err)
	_, err = hex.DecodeString("xyz")
	fmt.Println(err)
	

	buf := make([]byte, 8)
	binary.LittleEndian.PutUint32(buf, 0xdeadbeef)
	binary.BigEndian.PutUint16(buf[4:], 0x1234)
	fmt.Println(buf, binary.LittleEndian.Uint64(buf), binary.BigEndian.Uint32(buf))
	fmt.Println(binary.BigEndian.AppendUint32(nil, 7), binary.PutVarint(buf, -300), buf)
	v, n := binary.Varint(buf)
	fmt.Println(v, n)
	u, n := binary.Uvarint(binary.AppendUvarint(nil, 1<<40))
	fmt.Println(u, n)
}
