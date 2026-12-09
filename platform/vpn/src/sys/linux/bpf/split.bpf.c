// Per-app routing: a `cgroup/sock_create` program, attached at the cgroup2
// root, marks each new socket of the apps the host names (or, with `ONLY`,
// of every other app) so the routing policy sends its traffic around the
// tunnel. The mark is set as the socket is created, before any route is
// chosen, so no socket escapes it.
//
// It is C because rustc does not emit CO-RE relocations yet (the Aya book,
// "CO-RE support in Rust and Aya"); Aya applies the ones clang emits here
// against the running kernel's BTF, so the field reads below work on every
// kernel whatever its struct layouts.

// The uapi definitions used, from `linux/bpf.h`, declared here so the
// program builds without a target's kernel headers. They are kernel ABI and
// never change: the verifier maps `struct bpf_sock` offsets itself.
typedef unsigned char __u8;
typedef unsigned int __u32;
typedef long long __s64;
typedef unsigned long long __u64;
#define BPF_MAP_TYPE_HASH 1
struct bpf_sock {
	__u32 bound_dev_if;
	__u32 family;
	__u32 type;
	__u32 protocol;
	__u32 mark;
};

#define SEC(name) __attribute__((section(name), used))
#define __uint(name, val) int (*name)[val]
#define __type(name, val) typeof(val) *name

// Helper ids from `enum bpf_func_id` (`linux/bpf.h`).
static void *(*bpf_map_lookup_elem)(void *map, const void *key) = (void *)1;
static __u64 (*bpf_get_current_task)(void) = (void *)35;
static long (*bpf_probe_read_kernel)(void *dst, __u32 size, const void *unsafe_ptr) = (void *)113;

// The fields read, named as the kernel names them; CO-RE matches them by
// name in the running kernel's BTF.
struct super_block;
struct inode {
	unsigned long i_ino;
	long long i_size;
} __attribute__((preserve_access_index));
struct file {
	struct inode *f_inode;
} __attribute__((preserve_access_index));
struct mm_struct {
	struct file *exe_file;
} __attribute__((preserve_access_index));
struct task_struct {
	struct mm_struct *mm;
} __attribute__((preserve_access_index));

// An executable, by its inode number and size: `stat` reports both as the
// kernel holds them, unlike the device, which btrfs reports per subvolume.
struct app {
	__u64 ino;
	__s64 size;
};

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 4096);
	__type(key, struct app);
	__type(value, __u8);
} APPS SEC(".maps");

// Set by the loader: whether `APPS` lists the apps that use the tunnel, and
// the mark that routes around it.
volatile const __u32 ONLY = 0;
volatile const __u32 MARK = 0;

#define READ(dst, src) bpf_probe_read_kernel(&(dst), sizeof(dst), &(src))

SEC("cgroup/sock_create")
int split(struct bpf_sock *sock)
{
	struct task_struct *task = (struct task_struct *)bpf_get_current_task();
	struct mm_struct *mm = 0;
	struct file *exe = 0;
	struct inode *inode = 0;
	struct app app = {};
	int listed = 0;

	// A kernel thread has no `mm` and runs no app.
	if (!READ(mm, task->mm) && mm && !READ(exe, mm->exe_file) && exe &&
	    !READ(inode, exe->f_inode) && inode && !READ(app.ino, inode->i_ino) &&
	    !READ(app.size, inode->i_size))
		listed = bpf_map_lookup_elem(&APPS, &app) != 0;
	if (listed != (ONLY != 0))
		sock->mark = MARK;
	// Allow the socket.
	return 1;
}

char LICENSE[] SEC("license") = "Dual MIT/GPL";
