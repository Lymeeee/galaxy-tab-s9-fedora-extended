# Disable glibc 2.43+ AArch64 default 2 MiB THP malloc arenas to avoid
# multi-threaded RSS bloat on 8 GiB tablets.
case ":${GLIBC_TUNABLES:-}:" in
    *:glibc.malloc.hugetlb=*) ;;
    ::) export GLIBC_TUNABLES="glibc.malloc.hugetlb=0" ;;
    *)  export GLIBC_TUNABLES="${GLIBC_TUNABLES}:glibc.malloc.hugetlb=0" ;;
esac
