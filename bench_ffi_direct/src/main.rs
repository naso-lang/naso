use naso_ffi::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

fn main() {
    // Initialize the new completion-based async runtime
    let _ = naso_async_init_new();
    
    let addr = "0.0.0.0:8094";
    let bind_fd = naso_tcp_bind(addr.as_ptr(), addr.len());
    if bind_fd == 0 {
        eprintln!("Failed to bind to {}", addr);
        return;
    }
    let fd = bind_fd;
    println!("Server listening on {} (fd={})", addr, fd);
    
    let http_response = b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\nHello, World!";

    // Start a dedicated accept thread for the listener (gVisor-compatible)
    let _ = naso_start_accept_thread_new(fd);

    let running = Arc::new(AtomicBool::new(true));
    let mut handles = vec![];

    // Shared connection queue (accepted connections to be processed by workers)
    let conn_queue = Arc::new(Mutex::new(Vec::<u64>::new()));

    // SINGLE worker thread
    let worker_id = 0;
    let running_worker = running.clone();
    let conn_queue_worker = conn_queue.clone();
    let handle = thread::spawn(move || {
        let mut read_buf = [0u8; 1024];
        println!("Worker {} started", worker_id);
        
        while running_worker.load(Ordering::Relaxed) {
            // Always yield to process I/O completions (this is the hot path!)
            naso_yield_new();
            
            // Try to get a connection to process
            let client_fd = {
                let mut queue = conn_queue_worker.lock().unwrap();
                queue.pop()
            };
            
            if let Some(client_fd) = client_fd {
                // Start async read
                naso_read_async_new(client_fd, read_buf.as_mut_ptr(), 1024, client_fd as u64);
                
                // Loop until read completes
                loop {
                    naso_yield_new();
                    let bytes_read = naso_check_read_completion_new(client_fd);
                    if bytes_read > 0 {
                        // Start async write
                        naso_write_async_new(client_fd, http_response.as_ptr() as *mut u8, http_response.len(), client_fd as u64);
                        
                        // Loop until write completes
                        loop {
                            naso_yield_new();
                            let bytes_written = naso_check_write_completion_new(client_fd);
                            if bytes_written > 0 {
                                break;
                            }
                        }
                        break;
                    } else if bytes_read < 0 {
                        // Error
                        break;
                    }
                    // bytes_read == 0 means not ready yet
                }
                naso_close_async_new(client_fd, 0);
            }
        }
        println!("Worker {} stopped", worker_id);
    });
    handles.push(handle);

    // Accept thread - single thread handles all accepts
    let running_accept = running.clone();
    let conn_queue_accept = conn_queue.clone();
    let accept_handle = thread::spawn(move || {
        println!("Accept thread started");
        while running_accept.load(Ordering::Relaxed) {
            naso_yield_new();
            let client_fd = naso_check_accept_completion_new(fd);
            if client_fd != 0 {
                // Queue the connection for workers
                let mut queue = conn_queue_accept.lock().unwrap();
                queue.push(client_fd);
            }
        }
        println!("Accept thread stopped");
    });
    handles.push(accept_handle);

    // Handle shutdown gracefully
    ctrlc::set_handler(move || {
        println!("Shutting down...");
        running.store(false, Ordering::Relaxed);
    }).expect("Error setting Ctrl-C handler");

    // Wait for all workers
    for handle in handles {
        handle.join().unwrap();
    }
}