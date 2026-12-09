create_clock -name clk_a -period 10.0 [get_ports clk_a]
set_case_analysis 0 [get_ports test_mode]
set_input_delay -clock clk_a 1.0 [get_ports d_in]
