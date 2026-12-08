// A native Windows UI written entirely in Nexa using Win32 extern "C" calls.

extern "C" {
  function malloc(size: number): Pointer;
  function free(memory: Pointer): void;
  function GetModuleHandleA(name: Pointer): Pointer;
  function GetProcAddress(module: Pointer, name: Pointer): Pointer;
  function CreateWindowExA(exStyle: number, className: Pointer, windowName: Pointer,
      style: number, x: number, y: number, width: number, height: number,
      parent: Pointer, menu: number, instance: Pointer, param: Pointer): Pointer;
  function ShowWindow(window: Pointer, command: number): number;
  function UpdateWindow(window: Pointer): number;
  function SetWindowTextA(window: Pointer, text: Pointer): number;
  function SetWindowLongPtrA(window: Pointer, index: number, proc: Pointer): Pointer;
  function DefWindowProcA(window: Pointer, message: number, wparam: number, lparam: number): number;
  function DestroyWindow(window: Pointer): number;
  function PostQuitMessage(exitCode: number): void;
  function GetMessageA(message: Pointer, window: Pointer, min: number, max: number): number;
  function TranslateMessage(message: Pointer): number;
  function DispatchMessageA(message: Pointer): number;
}

function windowProc(window: Pointer, message: number, wparam: number, lparam: number): number {
  if (message === 16) {
    unsafe { DestroyWindow(window); }
    return 0;
  }
  if (message === 2) {
    unsafe { PostQuitMessage(0); }
    return 0;
  }
  if (message === 273) {
    let control: number = wparam % 65536;
    if (control === 1001) {
      unsafe { SetWindowTextA(window, std.toCString("Nexa Win32 UI - Action completed")); }
      return 0;
    }
    if (control === 1002) {
      unsafe { SetWindowTextA(window, std.toCString("Nexa Win32 UI - Ready")); }
      return 0;
    }
  }
  return unsafe { DefWindowProcA(window, message, wparam, lparam) };
}

function main(): number {
  let kernel: Pointer = unsafe { GetModuleHandleA(std.toCString("kernel32.dll")) };
  let nullPtr: Pointer = unsafe { GetProcAddress(kernel, std.toCString("NexaNullPointer")) };
  let window: Pointer = unsafe {
    CreateWindowExA(
      0,
      std.toCString("STATIC"),
      std.toCString("Nexa Win32 UI - Ready"),
      281939968,
      180, 140, 520, 300,
      nullPtr, 0, nullPtr, nullPtr
    )
  };

  if (window == nullPtr) {
    return 1;
  }

  let proc: Pointer = std.funcPtr("windowProc");
  unsafe { SetWindowLongPtrA(window, -4, proc); }

  unsafe {
    CreateWindowExA(0, std.toCString("STATIC"), std.toCString("NEXA  /  WIN32 DESKTOP"),
      1342177280, 32, 28, 430, 32, window, 1000, nullPtr, nullPtr);
    CreateWindowExA(0, std.toCString("BUTTON"), std.toCString("Run action"),
      1342177280, 32, 92, 190, 42, window, 1001, nullPtr, nullPtr);
    CreateWindowExA(0, std.toCString("BUTTON"), std.toCString("Reset title"),
      1342177280, 238, 92, 190, 42, window, 1002, nullPtr, nullPtr);
    ShowWindow(window, 5);
    UpdateWindow(window);
  }

  let message: Pointer = unsafe { malloc(48) };
  let running: boolean = true;
  while (running) {
    let result: number = unsafe { GetMessageA(message, nullPtr, 0, 0) };
    if (result > 0) {
      unsafe {
        TranslateMessage(message);
        DispatchMessageA(message);
      }
    } else {
      running = false;
    }
  }

  unsafe { free(message); }
  return 0;
}
