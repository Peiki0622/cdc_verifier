create_clock -name wclk -period 10.0 [get_ports wclk]
create_clock -name rclk -period 13.0 [get_ports rclk]
set_clock_groups -asynchronous -group {wclk} -group {rclk}
set_input_delay -clock wclk 1.0 [get_ports {wrst_n winc wdata}]
set_input_delay -clock rclk 1.0 [get_ports {rrst_n rinc}]
