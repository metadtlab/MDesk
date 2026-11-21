# Use the same privacy-window source revision as the upstream Windows build.
# Building it with the app ensures that installers and portable bundles both
# contain the component, without asking end users to locate a DLL themselves.
include(FetchContent)
if(POLICY CMP0135)
  cmake_policy(SET CMP0135 NEW)
endif()
FetchContent_Declare(mdesk_privacy_window
  URL "https://codeload.github.com/rustdesk-org/RustDeskTempTopMostWindow/zip/53b548a5398624f7149a382000397993542ad796"
  URL_HASH SHA256=56983afb9126dc4edcf6ff108b02a43ce37f46c1713d399a7fac27605989c3fb
)
FetchContent_MakeAvailable(mdesk_privacy_window)

set(PRIVACY_WINDOW_SOURCE "${mdesk_privacy_window_SOURCE_DIR}/WindowInjection")
add_library(WindowInjection SHARED
  "${PRIVACY_WINDOW_SOURCE}/dllmain.cpp"
  "${PRIVACY_WINDOW_SOURCE}/bitmap_loader.cpp"
  "${PRIVACY_WINDOW_SOURCE}/img.cpp"
)
target_compile_features(WindowInjection PRIVATE cxx_std_17)
target_compile_definitions(WindowInjection PRIVATE
  UNICODE _UNICODE WINDOWINJECTION_EXPORTS _WINDOWS _USRDLL
)
set_property(TARGET WindowInjection PROPERTY
  MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")
target_link_libraries(WindowInjection PRIVATE user32 ole32 gdi32 gdiplus windowscodecs)

install(TARGETS WindowInjection RUNTIME DESTINATION "${CMAKE_INSTALL_PREFIX}"
  COMPONENT Runtime)
install(FILES "${mdesk_privacy_window_SOURCE_DIR}/LICENSE"
  DESTINATION "${CMAKE_INSTALL_PREFIX}/data/licenses"
  RENAME privacy-window-MIT.txt COMPONENT Runtime)
