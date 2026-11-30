# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: Copyright The Lance Authors

cmake_minimum_required(VERSION 3.22)

# Run from the staged install prefix with the archive path outside the prefix.
if(NOT DEFINED ARCHIVE OR ARCHIVE STREQUAL "")
    message(FATAL_ERROR "Pass -DARCHIVE=<path> to name the release archive")
endif()

file(ARCHIVE_CREATE OUTPUT "${ARCHIVE}" PATHS .
    FORMAT gnutar COMPRESSION Zstd COMPRESSION_LEVEL 9)

get_filename_component(archive_name "${ARCHIVE}" NAME)
file(SHA256 "${ARCHIVE}" archive_sha256)
file(SHA512 "${ARCHIVE}" archive_sha512)
# The Linux release job checks the sidecars from every platform with GNU sum.
file(CONFIGURE OUTPUT "${ARCHIVE}.sha256"
    CONTENT "${archive_sha256}  ${archive_name}\n" NEWLINE_STYLE UNIX)
file(CONFIGURE OUTPUT "${ARCHIVE}.sha512"
    CONTENT "${archive_sha512}  ${archive_name}\n" NEWLINE_STYLE UNIX)
