// Sync benchmark using original naso_ffi FFI (proven to work on gVisor at ~419 req/s)
use naso_ffi::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

fn main() {
    // Use regular bind (not multithreaded)
    let addr = "0.0.0.0:8096";
    let bind_fd = naso_tcp_bind(addr.as_ptr(), addr.len());
    if bind_fd == 0 {
        eprintln!("Failed to bind to {}", addr);
        return;
    }
    let fd = bind_fd;
    println!("Server listening on {} (fd={})", addr, fd);

    let http_response = b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\nHello, World!";

    let running = Arc::new(AtomicBool::new(true));
    let mut handles = vec![];

    // Shared connection queue
    let conn_queue = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));

    // Worker threads - 4 workers
    for worker_id in 0..4 {
        let running_worker = running.clone();
        let conn_queue_worker = conn_queue.clone();
        let handle = thread::spawn(move || {
            let mut read_buf = [0u8; 1024];
            println!("Worker {} started", worker_id);

            while running_worker.load(Ordering::Relaxed) {
                // Try to get a connection to process
                let client_fd = {
                    let mut queue = conn_queue_worker.lock().unwrap();
                    queue.pop()
                };

                if let Some(client_fd) = client_fd {
                    // Read synchronously using original FFI
                    let bytes_read = naso_read(client_fd, read_buf.as_mut_ptr(), 1024);

                    if bytes_read > 0 {
                        // Write synchronously
                        let _ = naso_write(
                            client_fd,
                            http_response.as_ptr() as *mut u8,
                            http_response.len(),
                        );
                    }

                    naso_close(client_fd);
                } else {
                    std::thread::sleep(std::time::Duration::from_micros(100));
                }
            }
            println!("Worker {} stopped", worker_id);
        });
        handles.push(handle);
    }

    // Accept threads - multiple threads using legacy accept
    for accept_id in 0..4 {
        let running_accept = running.clone();
        let conn_queue_accept = conn_queue.clone();
        let accept_handle = thread::spawn(move || {
            println!("Accept thread {} started", accept_id);
            let mut out = [0u64, 0u64];
            while running_accept.load(Ordering::Relaxed) {
                let result = naso_tcp_accept(fd, out.as_mut_ptr());
                if result != 0 {
                    let client_fd = out[1];
                    let mut queue = conn_queue_accept.lock().unwrap();
                    queue.push(client_fd);
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            println!("Accept thread {} stopped", accept_id);
        });
        handles.push(accept_handle);
    }

    // Handle shutdown gracefully
    ctrlc::set_handler(move || {
        println!("Shutting down...");
        running.store(false, Ordering::Relaxed);
    })
    .expect("Error setting Ctrl-C handler");

    // Wait for all workers
    for handle in handles {
        handle.join().unwrap();
    }
}
