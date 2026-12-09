create_clock -name wclk -period 6.0 [get_ports wclk]
create_clock -name rclk -period 9.0 [get_ports rclk]
set_clock_groups -asynchronous -group {wclk} -group {rclk}
set_input_delay -clock wclk 0.5 [get_ports {winc wdata[*]}]
set_input_delay -clock rclk 0.5 [get_ports rinc]
set_output_delay -clock wclk 0.5 [get_ports wfull]
set_output_delay -clock rclk 0.5 [get_ports {rempty rdata_q[*]}]
