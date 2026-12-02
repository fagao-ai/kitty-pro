//go:build android

package main

/*
#include <android/log.h>
#include <stdlib.h>

static void kitty_easytier_log(const char *message) {
	__android_log_print(ANDROID_LOG_INFO, "KittyEasyTier", "%s", message);
}
*/
import "C"

import (
	"os"
	"path/filepath"
	"sync"
	"time"
	"unsafe"
)

var easyTierDebugFile struct {
	sync.Mutex
	file *os.File
	path string
}

// Some Android vendors (vivo) filter third-party logcat output entirely. The
// state directory is reachable through run-as, so a plain file there keeps
// the diagnostics readable on those devices.
func easyTierDebugSetFile(dir string) {
	easyTierDebugFile.Lock()
	defer easyTierDebugFile.Unlock()
	if easyTierDebugFile.file != nil {
		_ = easyTierDebugFile.file.Close()
		easyTierDebugFile.file = nil
	}
	path := filepath.Join(dir, "debug.log")
	file, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o600)
	if err != nil {
		return
	}
	easyTierDebugFile.file = file
	easyTierDebugFile.path = path
}

func easyTierDebugLog(message string) {
	value := C.CString(message)
	defer C.free(unsafe.Pointer(value))
	C.kitty_easytier_log(value)
	easyTierDebugFile.Lock()
	if easyTierDebugFile.file != nil {
		_, _ = easyTierDebugFile.file.WriteString(time.Now().Format("15:04:05.000") + " " + message + "\n")
	}
	easyTierDebugFile.Unlock()
}
