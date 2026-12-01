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

import "unsafe"

func easyTierDebugLog(message string) {
	value := C.CString(message)
	defer C.free(unsafe.Pointer(value))
	C.kitty_easytier_log(value)
}
