cmake_minimum_required(VERSION 3.16)
project(tgdriveoverlay LANGUAGES CXX)

set(QT_MAJOR_VERSION 6)
set(QT_DEFAULT_MAJOR_VERSION 6)
find_package(ECM REQUIRED NO_MODULE)
set(CMAKE_MODULE_PATH ${ECM_MODULE_PATH})
include(KDEInstallDirs)
include(KDECMakeSettings)
include(KDECompilerSettings NO_POLICY_SCOPE)

find_package(Qt6 REQUIRED COMPONENTS Core)
find_package(KF6 REQUIRED COMPONENTS KIO CoreAddons)

set(CMAKE_LIBRARY_OUTPUT_DIRECTORY ${CMAKE_BINARY_DIR}/bin)
kcoreaddons_add_plugin(tgdriveoverlay SOURCES tgdriveoverlay.cpp INSTALL_NAMESPACE "kf6/overlayicon")
target_link_libraries(tgdriveoverlay KF6::KIOCore KF6::CoreAddons Qt6::Core)
